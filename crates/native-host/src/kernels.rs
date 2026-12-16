//! Native ARM64/host fast-path implementations for `env.nativeKernel(op, a0, a1, a2) -> i32`.
//!
//! Each kernel mirrors the exact architectural side-effects (memory + x86 registers + flags)
//! of the recognized Complete Collection routines in `crates/compiler/src/translate/kernels/`.
//! If any guard fails (aliasing, out-of-bounds, unexpected alpha, insufficient budget),
//! the kernel returns `0` without mutating any guest state so Wasm falls back safely.

use crate::scheduler::ThreadStoreData;
use crate::smooth_pan::SmoothPanState;
use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Instant;
use symphonia::core::codecs::audio::{
    well_known::CODEC_ID_MP3, AudioCodecParameters, AudioDecoder,
};
use symphonia::core::packet::Packet;
use wasmtime::{AsContextMut, Caller, Global, Memory, Val};

pub(crate) trait KernelStore {
    fn k_regs(&self) -> [Global; 16];
    fn k_memory(&self) -> Memory;
    #[inline(always)]
    fn k_smooth_pan(&self) -> Option<Arc<SmoothPanState>> {
        None
    }
    #[inline(always)]
    fn k_publish_atomic_frame(&self) {}
}

impl KernelStore for ThreadStoreData {
    #[inline(always)]
    fn k_regs(&self) -> [Global; 16] {
        self.regs()
    }
    #[inline(always)]
    fn k_memory(&self) -> Memory {
        self.memory()
    }
    #[inline(always)]
    fn k_smooth_pan(&self) -> Option<Arc<SmoothPanState>> {
        Some(self.smooth_pan())
    }
    #[inline(always)]
    fn k_publish_atomic_frame(&self) {
        self.publish_atomic_frame();
    }
}

/// Backend-agnostic guest state interface for native kernels (`op = 1..=47`).
/// Implemented for both Wasmtime `Caller<T>` and direct 0-FFI `wasm2c` thread contexts.
pub(crate) trait KernelHost {
    fn k_get_reg(&mut self, idx: usize) -> u32;
    fn k_set_reg(&mut self, idx: usize, val: u32);
    fn k_mem(&mut self) -> &[u8];
    fn k_mem_mut(&mut self) -> &mut [u8];
    #[inline(always)]
    fn k_smooth_pan(&self) -> Option<Arc<SmoothPanState>> {
        None
    }
    #[inline(always)]
    fn k_publish_atomic_frame(&mut self) {}
}

impl<T: KernelStore> KernelHost for Caller<'_, T> {
    #[inline(always)]
    fn k_get_reg(&mut self, idx: usize) -> u32 {
        let g = self.data().k_regs()[idx];
        g.get(self.as_context_mut()).unwrap_i32() as u32
    }
    #[inline(always)]
    fn k_set_reg(&mut self, idx: usize, val: u32) {
        let g = self.data().k_regs()[idx];
        let _ = g.set(self.as_context_mut(), Val::I32(val as i32));
    }
    #[inline(always)]
    fn k_mem(&mut self) -> &[u8] {
        let mem = self.data().k_memory();
        mem.data(self.as_context_mut())
    }
    #[inline(always)]
    fn k_mem_mut(&mut self) -> &mut [u8] {
        let mem = self.data().k_memory();
        mem.data_mut(self.as_context_mut())
    }
    #[inline(always)]
    fn k_smooth_pan(&self) -> Option<Arc<SmoothPanState>> {
        self.data().k_smooth_pan()
    }
    #[inline(always)]
    fn k_publish_atomic_frame(&mut self) {
        self.data().k_publish_atomic_frame();
    }
}

static RLE8_OK: AtomicU64 = AtomicU64::new(0);
static RLE8_FALLBACK: [AtomicU64; 10] = [
    AtomicU64::new(0),
    AtomicU64::new(0),
    AtomicU64::new(0),
    AtomicU64::new(0),
    AtomicU64::new(0),
    AtomicU64::new(0),
    AtomicU64::new(0),
    AtomicU64::new(0),
    AtomicU64::new(0),
    AtomicU64::new(0),
];
static MP3_OK: AtomicU64 = AtomicU64::new(0);
static MP3_FALLBACK: AtomicU64 = AtomicU64::new(0);
static MP3_RESETS: AtomicU64 = AtomicU64::new(0);
static MP3_NONZERO: AtomicU64 = AtomicU64::new(0);
static ISO_WALL_OK: AtomicU64 = AtomicU64::new(0);
static ISO_WALL_FB: AtomicU64 = AtomicU64::new(0);
static ISO_MASKED_OK: AtomicU64 = AtomicU64::new(0);
static ISO_MASKED_FB: AtomicU64 = AtomicU64::new(0);
static GC_SWEEP_OK: AtomicU64 = AtomicU64::new(0);
static GC_SWEEP_YIELD: AtomicU64 = AtomicU64::new(0);
static SPR_ZBLIT_OK: AtomicU64 = AtomicU64::new(0);
static SPR_ZBLIT_FB: AtomicU64 = AtomicU64::new(0);
static MP3_REINT_OK: AtomicU64 = AtomicU64::new(0);
static PACODE_MAT_OK: AtomicU64 = AtomicU64::new(0);
static PACODE_MAT_FB: AtomicU64 = AtomicU64::new(0);
static ZMASK_OK: AtomicU64 = AtomicU64::new(0);
static ZMASK_FB: AtomicU64 = AtomicU64::new(0);
static SHADOW_OK: AtomicU64 = AtomicU64::new(0);
static SHADOW_FB: AtomicU64 = AtomicU64::new(0);
static SHADOW_FB_MASK: AtomicU32 = AtomicU32::new(0);
static EAXA_OK: AtomicU64 = AtomicU64::new(0);
static EAXA_REFILL: AtomicU64 = AtomicU64::new(0);
static AABB_OK: AtomicU64 = AtomicU64::new(0);
static AABB_FB: AtomicU64 = AtomicU64::new(0);
static UVSPAN_OK: AtomicU64 = AtomicU64::new(0);
static UVSPAN_FB: AtomicU64 = AtomicU64::new(0);
static ENTRY32_OK: AtomicU64 = AtomicU64::new(0);
static ENTRY32_FB: AtomicU64 = AtomicU64::new(0);
static TRIE_OK: AtomicU64 = AtomicU64::new(0);
static TRIE_FB: AtomicU64 = AtomicU64::new(0);
static SPR_ZWHOLE_OK: AtomicU64 = AtomicU64::new(0);
static SPR_ZWHOLE_FB: AtomicU64 = AtomicU64::new(0);
static PASS0_SKIP_ENABLED: AtomicBool = AtomicBool::new(true);
static PASS0_SKIP_OK: AtomicU64 = AtomicU64::new(0);
static PASS0_SKIP_PASS: AtomicU64 = AtomicU64::new(0);
static SMOOTH_PAN_TICKS: AtomicU64 = AtomicU64::new(0);
static SMOOTH_PAN_SCROLLS: AtomicU64 = AtomicU64::new(0);
static SMOOTH_PAN_STOPS: AtomicU64 = AtomicU64::new(0);
static SPR2_DECODE_OK: AtomicU64 = AtomicU64::new(0);
static SPR2_DECODE_FB: AtomicU64 = AtomicU64::new(0);
static WALL_FLAGS_OK: AtomicU64 = AtomicU64::new(0);
static WALL_FLAGS_FB: AtomicU64 = AtomicU64::new(0);
static PROJ_SYZ_OK: AtomicU64 = AtomicU64::new(0);
static PROJ_SYZ_FB: AtomicU64 = AtomicU64::new(0);
static TILE_SCR_OK: AtomicU64 = AtomicU64::new(0);
static TILE_SCR_FB: AtomicU64 = AtomicU64::new(0);
static SUBTILE_SCR_OK: AtomicU64 = AtomicU64::new(0);
static SUBTILE_SCR_FB: AtomicU64 = AtomicU64::new(0);
static AABB8_OK: AtomicU64 = AtomicU64::new(0);
static AABB8_FB: AtomicU64 = AtomicU64::new(0);
static PROJ_CTX_OK: AtomicU64 = AtomicU64::new(0);
static PROJ_CTX_FB: AtomicU64 = AtomicU64::new(0);
static POS_PROJ_OK: AtomicU64 = AtomicU64::new(0);
static POS_PROJ_FB: AtomicU64 = AtomicU64::new(0);
static FLOOR_LIGHT_OK: AtomicU64 = AtomicU64::new(0);
static FLOOR_LIGHT_FB: AtomicU64 = AtomicU64::new(0);
static ZMASK_WHOLE_OK: AtomicU64 = AtomicU64::new(0);
static ZMASK_WHOLE_FB: AtomicU64 = AtomicU64::new(0);
static ZMASK_WHOLE_FB_MASK: AtomicU32 = AtomicU32::new(0);
static MASKED_WHOLE_OK: AtomicU64 = AtomicU64::new(0);
static MASKED_WHOLE_FB: AtomicU64 = AtomicU64::new(0);
static MASKED_WHOLE_FB_MASK: AtomicU32 = AtomicU32::new(0);
static FLOOR_UNCLIP_OK: AtomicU64 = AtomicU64::new(0);
static FLOOR_UNCLIP_FB: AtomicU64 = AtomicU64::new(0);
static FLOOR_UNCLIP_FB_MASK: AtomicU32 = AtomicU32::new(0);
static FLOOR_CLIP_OK: AtomicU64 = AtomicU64::new(0);
static FLOOR_CLIP_FB: AtomicU64 = AtomicU64::new(0);
static FLOOR_CLIP_FB_MASK: AtomicU32 = AtomicU32::new(0);
static BLEND_LUT_OK: AtomicU64 = AtomicU64::new(0);
static BLEND_LUT_FB: AtomicU64 = AtomicU64::new(0);
static WORLD_CAPTURE_OK: AtomicU64 = AtomicU64::new(0);
static ATOMIC_PUBLISH_OK: AtomicU64 = AtomicU64::new(0);

const MAX_KERNEL_OP: usize = 56;
static KERNEL_PROFILING: AtomicBool = AtomicBool::new(false);
static KERNEL_CALLS: [AtomicU64; MAX_KERNEL_OP] = [const { AtomicU64::new(0) }; MAX_KERNEL_OP];
static KERNEL_NS: [AtomicU64; MAX_KERNEL_OP] = [const { AtomicU64::new(0) }; MAX_KERNEL_OP];

/// Profile-only (`--profile-boot`) return-VA histogram for `Spr2DecodeRow` (`op = 32`).
/// Zero overhead when `KERNEL_PROFILING` is false; used to verify E2.2 caller distribution.
const SPR2_CALLER_SLOTS: usize = 32;
static SPR2_CALLER_VA: [AtomicU32; SPR2_CALLER_SLOTS] =
    [const { AtomicU32::new(0) }; SPR2_CALLER_SLOTS];
static SPR2_CALLER_CNT: [AtomicU64; SPR2_CALLER_SLOTS] =
    [const { AtomicU64::new(0) }; SPR2_CALLER_SLOTS];
static SPR2_CALLER_OVERFLOW: AtomicU64 = AtomicU64::new(0);

#[inline]
fn record_spr2_caller_va_in(
    slots_va: &[AtomicU32],
    slots_cnt: &[AtomicU64],
    overflow: &AtomicU64,
    ret_addr: u32,
) {
    if ret_addr == 0 {
        return;
    }
    let len = slots_va.len().min(slots_cnt.len());
    for i in 0..len {
        let cur = slots_va[i].load(Ordering::Relaxed);
        if cur == ret_addr {
            slots_cnt[i].fetch_add(1, Ordering::Relaxed);
            return;
        }
        if cur == 0
            && match slots_va[i].compare_exchange(0, ret_addr, Ordering::AcqRel, Ordering::Acquire)
            {
                Ok(_) => true,
                Err(actual) => actual == ret_addr,
            }
        {
            slots_cnt[i].fetch_add(1, Ordering::Relaxed);
            return;
        }
    }
    overflow.fetch_add(1, Ordering::Relaxed);
}

#[inline]
fn record_spr2_caller_va(ret_addr: u32) {
    record_spr2_caller_va_in(
        &SPR2_CALLER_VA,
        &SPR2_CALLER_CNT,
        &SPR2_CALLER_OVERFLOW,
        ret_addr,
    );
}

/// Enable/disable per-kernel wall-time profiling (strictly gated behind `--profile-boot`).
pub fn set_kernel_profiling(enabled: bool) {
    KERNEL_PROFILING.store(enabled, Ordering::Relaxed);
}

/// Enable/disable the redundant Pass 0 skip (`op = 30`, default `true`; disable via `--no-pass0-skip`).
pub fn set_pass0_skip_enabled(enabled: bool) {
    PASS0_SKIP_ENABLED.store(enabled, Ordering::Relaxed);
}

fn kernel_op_name(op: usize) -> &'static str {
    match op {
        1 => "Compositor565Full",
        2 => "CompositorAlphaFull",
        3 => "CompositorAlphaMasked",
        4 => "StringHash",
        5 => "RectScanIndex",
        6 => "RectScanLastOrMax",
        7 => "CompositorAlphaWhole",
        8 => "RLE8",
        9 => "BitmapFont",
        10 => "MP3Decode",
        11 => "Mp3Deinterleave",
        12 => "IsoFloorSpan",
        13 => "HashIterNext",
        14 => "IsoWallCols",
        15 => "IsoMaskedSpan",
        16 => "CacheGcSweep",
        17 => "IsoSpriteZBlit",
        18 => "Mp3Reinterleave",
        19 => "PacodeMat3x3",
        20 => "IsoZMaskSpan",
        21 => "IsoShadowSpan",
        22 => "EaXaDecodeMono",
        23 => "EaXaStepMono",
        24 => "VertexAabb",
        25 => "IsoUvSpan",
        26 => "Entry32VecFind",
        27 => "TrieStringMatch",
        28 => "IsoSpriteZBlitWhole",
        29 => "IsoSpriteZBlitClipped",
        30 => "Pass0DrawSkip",
        31 => "HouseViewerSmoothPan",
        32 => "Spr2DecodeRow",
        33 => "IsoWallFlagsRot",
        34 => "IsoProjectScreenYZ",
        35 => "IsoTileToScreen",
        36 => "IsoSubtileToScreen",
        37 => "Aabb8CornerProject",
        38 => "IsoProjectToDrawCtx",
        39 => "IsoPosSetupAndProject",
        40 => "IsoFloorLightLookup",
        41 => "IsoZMaskDrawWhole",
        42 => "IsoMaskedDrawWhole",
        43 => "IsoFloorTileUnclipped",
        44 => "IsoFloorTileClipped",
        45 => "AlphaBlendLutInit",
        46 => "WorldCapture",
        47 => "AtomicFramePublish",
        _ => "Unknown",
    }
}

#[inline(always)]
fn rle8_fb(reason: usize) -> i32 {
    if reason < RLE8_FALLBACK.len() {
        RLE8_FALLBACK[reason].fetch_add(1, Ordering::Relaxed);
    }
    0
}

pub fn dump_kernel_stats(elapsed_ms: f64, frames: u64) {
    let rle_ok = RLE8_OK.load(Ordering::Relaxed);
    let rle_fb: Vec<(usize, u64)> = RLE8_FALLBACK
        .iter()
        .enumerate()
        .map(|(i, c)| (i, c.load(Ordering::Relaxed)))
        .filter(|(_, v)| *v > 0)
        .collect();
    let mp3_ok = MP3_OK.load(Ordering::Relaxed);
    let mp3_fb = MP3_FALLBACK.load(Ordering::Relaxed);
    let mp3_rst = MP3_RESETS.load(Ordering::Relaxed);
    let mp3_nz = MP3_NONZERO.load(Ordering::Relaxed);
    let wall_ok = ISO_WALL_OK.load(Ordering::Relaxed);
    let wall_fb = ISO_WALL_FB.load(Ordering::Relaxed);
    let mask_ok = ISO_MASKED_OK.load(Ordering::Relaxed);
    let mask_fb = ISO_MASKED_FB.load(Ordering::Relaxed);
    let gc_ok = GC_SWEEP_OK.load(Ordering::Relaxed);
    let gc_yd = GC_SWEEP_YIELD.load(Ordering::Relaxed);
    let sz_ok = SPR_ZBLIT_OK.load(Ordering::Relaxed);
    let sz_fb = SPR_ZBLIT_FB.load(Ordering::Relaxed);
    let reint_ok = MP3_REINT_OK.load(Ordering::Relaxed);
    let mat_ok = PACODE_MAT_OK.load(Ordering::Relaxed);
    let mat_fb = PACODE_MAT_FB.load(Ordering::Relaxed);
    let zm_ok = ZMASK_OK.load(Ordering::Relaxed);
    let zm_fb = ZMASK_FB.load(Ordering::Relaxed);
    let sh_ok = SHADOW_OK.load(Ordering::Relaxed);
    let sh_fb = SHADOW_FB.load(Ordering::Relaxed);
    let sh_mask = SHADOW_FB_MASK.load(Ordering::Relaxed);
    let xa_ok = EAXA_OK.load(Ordering::Relaxed);
    let xa_rf = EAXA_REFILL.load(Ordering::Relaxed);
    let ab_ok = AABB_OK.load(Ordering::Relaxed);
    let ab_fb = AABB_FB.load(Ordering::Relaxed);
    let uv_ok = UVSPAN_OK.load(Ordering::Relaxed);
    let uv_fb = UVSPAN_FB.load(Ordering::Relaxed);
    let e32_ok = ENTRY32_OK.load(Ordering::Relaxed);
    let e32_fb = ENTRY32_FB.load(Ordering::Relaxed);
    let trie_ok = TRIE_OK.load(Ordering::Relaxed);
    let trie_fb = TRIE_FB.load(Ordering::Relaxed);
    let szw_ok = SPR_ZWHOLE_OK.load(Ordering::Relaxed);
    let szw_fb = SPR_ZWHOLE_FB.load(Ordering::Relaxed);
    let p0_ok = PASS0_SKIP_OK.load(Ordering::Relaxed);
    let p0_pass = PASS0_SKIP_PASS.load(Ordering::Relaxed);
    let sp_ticks = SMOOTH_PAN_TICKS.load(Ordering::Relaxed);
    let sp_scrolls = SMOOTH_PAN_SCROLLS.load(Ordering::Relaxed);
    let sp_stops = SMOOTH_PAN_STOPS.load(Ordering::Relaxed);
    let s2d_ok = SPR2_DECODE_OK.load(Ordering::Relaxed);
    let s2d_fb = SPR2_DECODE_FB.load(Ordering::Relaxed);
    let wf_ok = WALL_FLAGS_OK.load(Ordering::Relaxed);
    let wf_fb = WALL_FLAGS_FB.load(Ordering::Relaxed);
    let syz_ok = PROJ_SYZ_OK.load(Ordering::Relaxed);
    let syz_fb = PROJ_SYZ_FB.load(Ordering::Relaxed);
    let ts_ok = TILE_SCR_OK.load(Ordering::Relaxed);
    let ts_fb = TILE_SCR_FB.load(Ordering::Relaxed);
    let sts_ok = SUBTILE_SCR_OK.load(Ordering::Relaxed);
    let sts_fb = SUBTILE_SCR_FB.load(Ordering::Relaxed);
    let ab8_ok = AABB8_OK.load(Ordering::Relaxed);
    let ab8_fb = AABB8_FB.load(Ordering::Relaxed);
    let pctx_ok = PROJ_CTX_OK.load(Ordering::Relaxed);
    let pctx_fb = PROJ_CTX_FB.load(Ordering::Relaxed);
    let ppr_ok = POS_PROJ_OK.load(Ordering::Relaxed);
    let ppr_fb = POS_PROJ_FB.load(Ordering::Relaxed);
    let fl_ok = FLOOR_LIGHT_OK.load(Ordering::Relaxed);
    let fl_fb = FLOOR_LIGHT_FB.load(Ordering::Relaxed);
    let zmw_ok = ZMASK_WHOLE_OK.load(Ordering::Relaxed);
    let zmw_fb = ZMASK_WHOLE_FB.load(Ordering::Relaxed);
    let zmw_mask = ZMASK_WHOLE_FB_MASK.load(Ordering::Relaxed);
    let mkw_ok = MASKED_WHOLE_OK.load(Ordering::Relaxed);
    let mkw_fb = MASKED_WHOLE_FB.load(Ordering::Relaxed);
    let mkw_mask = MASKED_WHOLE_FB_MASK.load(Ordering::Relaxed);
    let fu_ok = FLOOR_UNCLIP_OK.load(Ordering::Relaxed);
    let fu_fb = FLOOR_UNCLIP_FB.load(Ordering::Relaxed);
    let fu_mask = FLOOR_UNCLIP_FB_MASK.load(Ordering::Relaxed);
    let fc_ok = FLOOR_CLIP_OK.load(Ordering::Relaxed);
    let fc_fb = FLOOR_CLIP_FB.load(Ordering::Relaxed);
    let fc_mask = FLOOR_CLIP_FB_MASK.load(Ordering::Relaxed);
    let bl_ok = BLEND_LUT_OK.load(Ordering::Relaxed);
    let bl_fb = BLEND_LUT_FB.load(Ordering::Relaxed);
    let wc_ok = WORLD_CAPTURE_OK.load(Ordering::Relaxed);
    let ap_ok = ATOMIC_PUBLISH_OK.load(Ordering::Relaxed);
    if rle_ok > 0
        || !rle_fb.is_empty()
        || mp3_ok > 0
        || mp3_fb > 0
        || wall_ok > 0
        || mask_ok > 0
        || gc_ok > 0
        || sz_ok > 0
        || reint_ok > 0
        || mat_ok > 0
        || mat_fb > 0
        || zm_ok > 0
        || sh_ok > 0
        || sh_fb > 0
        || xa_ok > 0
        || ab_ok > 0
        || uv_ok > 0
        || e32_ok > 0
        || e32_fb > 0
        || trie_ok > 0
        || trie_fb > 0
        || szw_ok > 0
        || szw_fb > 0
        || p0_ok > 0
        || p0_pass > 0
        || sp_ticks > 0
        || s2d_ok > 0
        || wf_ok > 0
        || syz_ok > 0
        || ts_ok > 0
        || sts_ok > 0
        || ab8_ok > 0
        || pctx_ok > 0
        || ppr_ok > 0
        || fl_ok > 0
        || zmw_ok > 0
        || zmw_fb > 0
        || mkw_ok > 0
        || mkw_fb > 0
        || fu_ok > 0
        || fu_fb > 0
        || fc_ok > 0
        || fc_fb > 0
        || bl_ok > 0
        || bl_fb > 0
    {
        println!("\n--- Native Kernel Diagnostics ---");
        println!("  RLE8 (op=8): ok={rle_ok}, fallbacks={rle_fb:?}");
        println!("  MP3 (op=10): ok={mp3_ok}, nonzero={mp3_nz}, fallback={mp3_fb}, resets={mp3_rst}");
        println!("  IsoWallCols (op=14): ok={wall_ok}, fallback={wall_fb}");
        println!("  IsoMaskedSpan (op=15): ok={mask_ok}, fallback={mask_fb}");
        println!("  CacheGcSweep (op=16): done={gc_ok}, yield={gc_yd}");
        println!("  IsoSpriteZBlit (op=17): ok={sz_ok}, fallback={sz_fb}");
        println!("  Mp3Reinterleave (op=18): ok={reint_ok}");
        println!("  PacodeMat3x3 (op=19): ok={mat_ok}, fallback={mat_fb}");
        println!("  IsoZMaskSpan (op=20): ok={zm_ok}, fallback={zm_fb}");
        println!("  IsoShadowSpan (op=21): ok={sh_ok}, fallback={sh_fb}, mask=0x{sh_mask:x}");
        println!("  EaXaMono (op=22/23): ok={xa_ok}, refill_yield={xa_rf}");
        println!("  VertexAabb (op=24): ok={ab_ok}, fallback={ab_fb}");
        println!("  IsoUvSpan (op=25): ok={uv_ok}, fallback={uv_fb}");
        println!("  Entry32VecFind (op=26): ok={e32_ok}, fallback={e32_fb}");
        println!("  TrieStringMatch (op=27): ok={trie_ok}, fallback={trie_fb}");
        println!("  IsoSpriteZBlitWhole (op=28/29): ok={szw_ok}, fallback={szw_fb}");
        println!("  Pass0DrawSkip (op=30): skipped={p0_ok}, passed={p0_pass}");
        println!("  HouseViewerSmoothPan (op=31): ticks={sp_ticks}, scrolls={sp_scrolls}, stops={sp_stops}");
        println!("  Spr2DecodeRow (op=32): ok={s2d_ok}, fallback={s2d_fb}");
        println!("  IsoWallFlagsRot (op=33): ok={wf_ok}, fallback={wf_fb}");
        println!("  IsoProjectScreenYZ (op=34): ok={syz_ok}, fallback={syz_fb}");
        println!("  IsoTileToScreen (op=35): ok={ts_ok}, fallback={ts_fb}");
        println!("  IsoSubtileToScreen (op=36): ok={sts_ok}, fallback={sts_fb}");
        println!("  Aabb8CornerProject (op=37): ok={ab8_ok}, fallback={ab8_fb}");
        println!("  IsoProjectToDrawCtx (op=38): ok={pctx_ok}, fallback={pctx_fb}");
        println!("  IsoPosSetupAndProject (op=39): ok={ppr_ok}, fallback={ppr_fb}");
        println!("  IsoFloorLightLookup (op=40): ok={fl_ok}, fallback={fl_fb}");
        println!("  IsoZMaskDrawWhole (op=41): ok={zmw_ok}, fallback={zmw_fb}, mask=0x{zmw_mask:x}");
        println!("  IsoMaskedDrawWhole (op=42): ok={mkw_ok}, fallback={mkw_fb}, mask=0x{mkw_mask:x}");
        println!("  IsoFloorTileUnclipped (op=43): ok={fu_ok}, fallback={fu_fb}, mask=0x{fu_mask:x}");
        println!("  IsoFloorTileClipped (op=44): ok={fc_ok}, fallback={fc_fb}, mask=0x{fc_mask:x}");
        println!("  AlphaBlendLutInit (op=45): ok={bl_ok}, fallback={bl_fb}");
        if wc_ok > 0 || ap_ok > 0 {
            println!("  WorldCapture (op=46): ok={wc_ok}, AtomicFramePublish (op=47): ok={ap_ok}");
        }
        let (pf, ps, pz, pfb) = crate::iso_parallel::parallel_iso_stats();
        if crate::iso_parallel::is_parallel_iso_enabled() || pf > 0 || ps > 0 || pz > 0 {
            println!(
                "  ParallelIso (enabled={}, bands={}): floor_par={pf}, sprite_par={ps}, zmask_par={pz}, small_1core={pfb}",
                crate::iso_parallel::is_parallel_iso_enabled(),
                crate::iso_parallel::pool_max_bands()
            );
        }
    }

    if KERNEL_PROFILING.load(Ordering::Relaxed) {
        let mut rows: Vec<(usize, u64, u64)> = (0..MAX_KERNEL_OP)
            .filter_map(|op| {
                let calls = KERNEL_CALLS[op].load(Ordering::Relaxed);
                if calls > 0 {
                    Some((op, calls, KERNEL_NS[op].load(Ordering::Relaxed)))
                } else {
                    None
                }
            })
            .collect();
        if !rows.is_empty() {
            rows.sort_by(|a, b| b.2.cmp(&a.2));
            let total_calls: u64 = rows.iter().map(|r| r.1).sum();
            let total_ms: f64 = rows.iter().map(|r| r.2 as f64).sum::<f64>() / 1e6;
            let f_div = frames.max(1) as f64;
            let wall = elapsed_ms.max(1.0);
            println!(
                "\n--- Native Kernel Timing ({} calls, {:.1} ms = {:.1}% of wall, {:.2} ms/frame) ---",
                total_calls,
                total_ms,
                total_ms * 100.0 / wall,
                total_ms / f_div
            );
            for (op, calls, ns) in rows {
                let ms = ns as f64 / 1e6;
                let us_per_call = (ns as f64 / 1000.0) / (calls as f64);
                println!(
                    "  {:9} calls | {:8.1} ms ({:5.1}% | {:6.2} ms/f | {:6.2} us/c) | {} (op={})",
                    calls,
                    ms,
                    ms * 100.0 / wall,
                    ms / f_div,
                    us_per_call,
                    kernel_op_name(op),
                    op
                );
            }
        }
        let mut spr2_callers: Vec<(u32, u64)> = (0..SPR2_CALLER_SLOTS)
            .filter_map(|i| {
                let va = SPR2_CALLER_VA[i].load(Ordering::Relaxed);
                let cnt = SPR2_CALLER_CNT[i].load(Ordering::Relaxed);
                (va != 0 && cnt > 0).then_some((va, cnt))
            })
            .collect();
        let spr2_overflow = SPR2_CALLER_OVERFLOW.load(Ordering::Relaxed);
        if !spr2_callers.is_empty() || spr2_overflow > 0 {
            spr2_callers.sort_by_key(|a| std::cmp::Reverse(a.1));
            let total_c: u64 = spr2_callers.iter().map(|(_, c)| *c).sum::<u64>() + spr2_overflow;
            let denom = total_c.max(1) as f64;
            let f_div = frames.max(1) as f64;
            println!(
                "[profile] Spr2DecodeRow (op=32) caller return-VA histogram ({} calls):",
                total_c
            );
            for (va, cnt) in &spr2_callers {
                println!(
                    "  ret=0x{:08x} | {:9} calls ({:5.1}% | {:6.1} /f)",
                    va,
                    cnt,
                    (*cnt as f64) * 100.0 / denom,
                    (*cnt as f64) / f_div
                );
            }
            if spr2_overflow > 0 {
                println!(
                    "  ret=<overflow> | {:9} calls ({:5.1}%)",
                    spr2_overflow,
                    (spr2_overflow as f64) * 100.0 / denom
                );
            }
        }
    }
}

const EAX: usize = 0;
const ECX: usize = 1;
const EDX: usize = 2;
const EBX: usize = 3;
const ESP: usize = 4;
const EBP: usize = 5;
const ESI: usize = 6;
const EDI: usize = 7;
const FLAGS: usize = 8;
const FP_TOP: usize = 9;
const TRAP_VA: usize = 11;
const ACTUAL_RETURN: usize = 14;
const TEB_BASE: usize = 15;

const ZF: u32 = 0x40;
const PF: u32 = 0x04;
const SF: u32 = 0x80;

const ALPHA: u32 = 0x6e5c0c;
const SOURCE: u32 = 0x6e5c4c;
const PREVIOUS: u32 = 0x6e5d0c;
const BLEND: u32 = 0x6e5e5c;
const DATA_BYTES: u32 = BLEND + 32768 - ALPHA;

#[inline(always)]
fn get_reg<H: KernelHost>(caller: &mut H, idx: usize) -> u32 {
    caller.k_get_reg(idx)
}

#[inline(always)]
fn set_reg<H: KernelHost>(caller: &mut H, idx: usize, val: u32) {
    caller.k_set_reg(idx, val);
}

#[inline(always)]
fn disjoint(a: u32, alen: u32, b: u32, blen: u32) -> bool {
    let a_end = u64::from(a) + u64::from(alen);
    let b_end = u64::from(b) + u64::from(blen);
    a_end <= u64::from(b) || b_end <= u64::from(a)
}

#[inline(always)]
fn within(addr: u32, len: u32, mem_len: usize) -> bool {
    (u64::from(addr) + u64::from(len)) <= (mem_len as u64)
}

#[inline(always)]
unsafe fn read_u16_le(base: *const u8, addr: u32) -> u32 {
    let p = base.add(addr as usize);
    u32::from(u16::from_le_bytes([*p, *p.add(1)]))
}

#[inline(always)]
unsafe fn write_u16_le(base: *mut u8, addr: u32, val: u32) {
    let b = (val as u16).to_le_bytes();
    let p = base.add(addr as usize);
    *p = b[0];
    *p.add(1) = b[1];
}

#[inline(always)]
unsafe fn read_u32_le(base: *const u8, addr: u32) -> u32 {
    let p = base.add(addr as usize);
    u32::from_le_bytes([*p, *p.add(1), *p.add(2), *p.add(3)])
}

#[inline(always)]
unsafe fn write_u32_le(base: *mut u8, addr: u32, val: u32) {
    let b = val.to_le_bytes();
    let p = base.add(addr as usize);
    *p = b[0];
    *p.add(1) = b[1];
    *p.add(2) = b[2];
    *p.add(3) = b[3];
}

/// Bit-exact RGB565 channel blend matching `compositor.rs::channels()`.
/// Returns `(res, out_a, out_b, out_t2)`.
#[inline(always)]
unsafe fn blend_channels(blend_ptr: *const u8, a: u32, b: u32, t1: u32) -> (u32, u32, u32, u32) {
    let t2 = (((a >> 11) & 31) + t1) << 5;
    let r = u32::from(*blend_ptr.add((t2 + ((b >> 11) & 31)) as usize));
    let g_row = (((a >> 6) & 31) + t1) << 5;
    let g = u32::from(*blend_ptr.add((g_row + ((b >> 6) & 31)) as usize));
    let b_row = ((a & 31) + t1) << 5;
    let out_b = b & 31;
    let out_a = u32::from(*blend_ptr.add((b_row + out_b) as usize));
    let res = (((r << 5) | g) << 6) | out_a;
    (res, out_a, out_b, t2)
}

/// Dispatch `env.nativeKernel(op, budget, arg1, arg2) -> consumed_ticks (0 = fallback)`.
pub(crate) fn handle_native_kernel<H: KernelHost>(
    caller: &mut H,
    op: i32,
    budget: i32,
    _arg1: i32,
    _arg2: i32,
) -> i32 {
    if !KERNEL_PROFILING.load(Ordering::Relaxed) {
        return dispatch_native_kernel(caller, op, budget as u32);
    }
    let t0 = Instant::now();
    let res = dispatch_native_kernel(caller, op, budget as u32);
    let idx = op as usize;
    if idx < MAX_KERNEL_OP {
        KERNEL_CALLS[idx].fetch_add(1, Ordering::Relaxed);
        KERNEL_NS[idx].fetch_add(t0.elapsed().as_nanos() as u64, Ordering::Relaxed);
    }
    res
}

#[inline(always)]
fn dispatch_native_kernel<H: KernelHost>(
    caller: &mut H,
    op: i32,
    budget_u: u32,
) -> i32 {
    match op {
        1 => compositor_565_full(caller, budget_u),
        2 => compositor_alpha_full(caller, budget_u),
        3 => compositor_alpha_masked(caller, budget_u),
        4 => string_hash(caller, budget_u),
        5 => rect_scan_index(caller),
        6 => rect_scan_last_or_max(caller),
        7 => compositor_alpha_whole(caller),
        8 => rle8_blit_rgb565(caller),
        9 => bitmap_font_glyph_blit(caller),
        10 => mp3_decode_frame(caller),
        11 => mp3_deinterleave_pcm(caller),
        12 => iso_floor_span(caller),
        13 => hash_iter_next(caller),
        14 => iso_wall_cols(caller),
        15 => iso_masked_span(caller),
        16 => cache_gc_sweep(caller),
        17 => iso_sprite_z_blit(caller),
        18 => mp3_reinterleave(caller),
        19 => pacode_mat3x3(caller),
        20 => iso_z_mask_span(caller),
        21 => iso_shadow_span(caller),
        22 => ea_xa_decode_mono(caller),
        23 => ea_xa_step_mono_whole(caller),
        24 => vertex_aabb(caller),
        25 => iso_uv_span(caller),
        26 => entry32_vec_find(caller),
        27 => trie_string_match(caller),
        28 => iso_sprite_z_blit_whole(caller, false),
        29 => iso_sprite_z_blit_whole(caller, true),
        30 => pass0_draw_skip(caller),
        31 => house_viewer_smooth_pan(caller),
        32 => spr2_decode_row(caller),
        33 => iso_wall_flags_rot(caller),
        34 => iso_project_screen_yz(caller),
        35 => iso_tile_to_screen(caller),
        36 => iso_subtile_to_screen(caller),
        37 => aabb_8corner_project(caller),
        38 => iso_project_to_draw_ctx(caller),
        39 => iso_pos_setup_and_project(caller),
        40 => iso_floor_light_lookup(caller),
        41 => iso_z_mask_draw_whole(caller),
        42 => iso_masked_draw_whole(caller),
        43 => iso_floor_tile_whole(caller, false),
        44 => iso_floor_tile_whole(caller, true),
        45 => alpha_blend_lut_init(caller),
        46 => world_capture(caller),
        47 => atomic_frame_publish(caller),
        _ => 0,
    }
}

/// `op = 1`: `0x499c44` (`0x499b54` all-blended 32-pixel RGB565 span).
fn compositor_565_full<H: KernelHost>(caller: &mut H, budget: u32) -> i32 {
    let edi = get_reg(caller, EDI);
    if edi != 31 {
        return 0;
    }
    let edx = get_reg(caller, EDX);
    if edx >= 64 || (edx & 1) != 0 {
        return 0;
    }
    let count = (64 - edx) >> 1;
    if count == 0 || count > budget {
        return 0;
    }
    let ebp = get_reg(caller, EBP);
    let esp = get_reg(caller, ESP);
    if ebp < 24 || esp < 4 {
        return 0;
    }
    let frame = ebp - 24;
    let pushed = esp - 4;

    let data = caller.k_mem_mut();
    let mem_len = data.len();

    if !within(ALPHA, DATA_BYTES, mem_len)
        || !within(frame, 52, mem_len)
        || !disjoint(frame, 52, ALPHA, DATA_BYTES)
        || !within(pushed, 4, mem_len)
        || !disjoint(pushed, 4, ALPHA, DATA_BYTES)
        || !disjoint(pushed, 4, frame, 52)
    {
        return 0;
    }

    let base = data.as_mut_ptr();
    let dst_slot = ebp + 24;
    let mut dst = unsafe { read_u32_le(base, dst_slot) };
    let bytes = count * 2;
    if !within(dst, bytes, mem_len)
        || !disjoint(dst, bytes, ALPHA, DATA_BYTES)
        || !disjoint(dst, bytes, frame, 52)
        || !disjoint(dst, bytes, pushed, 4)
    {
        return 0;
    }

    // Validate all alpha values <= 255 before mutating guest state.
    unsafe {
        let mut idx = edx;
        while idx < 64 {
            if read_u16_le(base, ALPHA + idx) > 255 {
                return 0;
            }
            idx += 2;
        }

        let blend_ptr = base.add(BLEND as usize);
        let mut idx = edx;
        let mut last_t1 = 0u32;
        let mut last_b = 0u32;
        let mut last_t2 = 0u32;
        let mut last_res = 0u32;
        while idx < 64 {
            let alpha = read_u16_le(base, ALPHA + idx);
            let t1 = (alpha >> 3) << 5;
            if idx + 2 < 64 && t1 == 0 {
                // alpha < 8: quantized weight 0 -> previous pixel directly (0 BLEND table misses)
                let b = read_u16_le(base, PREVIOUS + idx);
                write_u16_le(base, dst, b & 0xf7df);
            } else {
                let a = read_u16_le(base, SOURCE + idx);
                let b = read_u16_le(base, PREVIOUS + idx);
                let (res, _out_a, out_b, out_t2) = blend_channels(blend_ptr, a, b, t1);
                write_u16_le(base, dst, res);
                last_t1 = t1;
                last_b = out_b;
                last_t2 = out_t2;
                last_res = res;
            }
            idx += 2;
            dst = dst.wrapping_add(2);
        }

        write_u32_le(base, pushed, 31);
        write_u32_le(base, frame, last_t1);
        write_u32_le(base, dst_slot, dst);

        set_reg(caller, EAX, dst.wrapping_sub(2));
        set_reg(caller, ECX, last_b);
        set_reg(caller, EBX, last_t2);
        set_reg(caller, ESI, last_res);
        set_reg(caller, EDX, 64);
        set_reg(caller, FLAGS, ZF | PF);
    }

    count as i32
}

/// `op = 2`: `0x49892f` (`0x498830` all-blended 32-pixel span, 8-bit alpha).
fn compositor_alpha_full<H: KernelHost>(caller: &mut H, budget: u32) -> i32 {
    let esi = get_reg(caller, ESI);
    if esi >= 64 || (esi & 1) != 0 {
        return 0;
    }
    let count = (64 - esi) >> 1;
    if count == 0 || count > budget {
        return 0;
    }
    let ebp = get_reg(caller, EBP);
    if ebp < 12 {
        return 0;
    }
    let frame = ebp - 12;

    let data = caller.k_mem_mut();
    let mem_len = data.len();

    if !within(ALPHA, DATA_BYTES, mem_len)
        || !within(frame, 44, mem_len)
        || !disjoint(frame, 44, ALPHA, DATA_BYTES)
    {
        return 0;
    }

    let base = data.as_mut_ptr();
    let src_slot = ebp + 28;
    let mut src = unsafe { read_u32_le(base, src_slot) };
    let dst_off = unsafe { read_u32_le(base, ebp + 8) };
    let mut dst = src.wrapping_add(dst_off);
    let bytes = count * 2;

    if !within(src, bytes, mem_len)
        || !within(dst, bytes, mem_len)
        || !disjoint(src, bytes, frame, 44)
        || !disjoint(dst, bytes, frame, 44)
        || !disjoint(dst, bytes, ALPHA, DATA_BYTES)
        || !disjoint(dst, bytes, src, bytes)
    {
        return 0;
    }

    unsafe {
        let blend_ptr = base.add(BLEND as usize);
        let mut idx = esi;
        let mut last_t1 = 0u32;
        let mut last_b = 0u32;
        let mut last_t2 = 0u32;
        let mut last_res = 0u32;
        while idx < 64 {
            let alpha = u32::from(*base.add((ALPHA + idx) as usize));
            let t1 = (alpha >> 3) << 5;
            let a = read_u16_le(base, src);
            let b = read_u16_le(base, PREVIOUS + idx);
            let (res, _out_a, out_b, out_t2) = blend_channels(blend_ptr, a, b, t1);
            write_u16_le(base, dst, res);
            last_t1 = t1;
            last_b = out_b;
            last_t2 = out_t2;
            last_res = res;
            idx += 2;
            src = src.wrapping_add(2);
            dst = dst.wrapping_add(2);
        }

        write_u32_le(base, frame, last_t1);
        write_u32_le(base, src_slot, src);

        set_reg(caller, EAX, dst_off);
        set_reg(caller, ECX, src.wrapping_sub(2));
        set_reg(caller, EDX, last_b);
        set_reg(caller, EBX, last_t2);
        set_reg(caller, EDI, last_res);
        set_reg(caller, ESI, 64);
        set_reg(caller, FLAGS, ZF | PF);
    }

    count as i32
}

/// `op = 3`: `0x4989ff` (`0x498830` masked 32-pixel span, bit-skipping via `trailing_zeros`).
fn compositor_alpha_masked<H: KernelHost>(caller: &mut H, budget: u32) -> i32 {
    let esi = get_reg(caller, ESI);
    if esi >= 64 || (esi & 1) != 0 {
        return 0;
    }
    let pixels = (64 - esi) >> 1;
    let ticks = pixels * 2;
    if ticks == 0 || ticks > budget {
        return 0;
    }
    let ebp = get_reg(caller, EBP);
    if ebp < 40 {
        return 0;
    }
    let frame = ebp - 40;

    let data = caller.k_mem_mut();
    let mem_len = data.len();

    if !within(ALPHA, DATA_BYTES, mem_len)
        || !within(frame, 72, mem_len)
        || !disjoint(frame, 72, ALPHA, DATA_BYTES)
    {
        return 0;
    }

    let base = data.as_mut_ptr();
    let bit_slot = ebp - 12;
    let start_bit = esi >> 1;
    let cur_bit = unsafe { read_u32_le(base, bit_slot) };
    if cur_bit != (1u32 << start_bit) {
        return 0;
    }

    let mask = unsafe { read_u32_le(base, ebp + 28) };
    let src_slot = ebp - 8;
    let src_start = unsafe { read_u32_le(base, src_slot) };
    let dst_off = unsafe { read_u32_le(base, ebp + 8) };
    let dst_start = src_start.wrapping_add(dst_off);
    let bytes = pixels * 2;

    if !within(src_start, bytes, mem_len)
        || !within(dst_start, bytes, mem_len)
        || !disjoint(src_start, bytes, frame, 72)
        || !disjoint(dst_start, bytes, frame, 72)
        || !disjoint(dst_start, bytes, ALPHA, DATA_BYTES)
        || !disjoint(dst_start, bytes, src_start, bytes)
    {
        return 0;
    }

    let active_mask = mask >> start_bit;

    unsafe {
        // Validate alpha <= 255 for all selected pixels before mutating state.
        let mut check_m = active_mask;
        while check_m != 0 {
            let rel = check_m.trailing_zeros();
            let idx = esi + (rel << 1);
            if read_u16_le(base, ALPHA + idx) > 255 {
                return 0;
            }
            check_m &= check_m - 1;
        }

        if active_mask != 0 {
            let blend_ptr = base.add(BLEND as usize);
            let mut m = active_mask;
            let mut last_t1 = 0u32;
            let mut last_b = 0u32;
            let mut last_t2 = 0u32;
            let mut last_res = 0u32;
            let mut last_src = 0u32;
            while m != 0 {
                let rel = m.trailing_zeros();
                let off = rel << 1;
                let idx = esi + off;
                let alpha = read_u16_le(base, ALPHA + idx);
                let t1 = (alpha >> 3) << 5;
                let s_ptr = src_start.wrapping_add(off);
                let a = read_u16_le(base, s_ptr);
                let b = read_u16_le(base, PREVIOUS + idx);
                let (res, _out_a, out_b, out_t2) = blend_channels(blend_ptr, a, b, t1);
                write_u16_le(base, dst_start.wrapping_add(off), res);
                last_t1 = t1;
                last_b = out_b;
                last_t2 = out_t2;
                last_res = res;
                last_src = s_ptr;
                m &= m - 1;
            }
            write_u32_le(base, frame, last_t1);
            set_reg(caller, ECX, last_src);
            set_reg(caller, EDX, last_b);
            set_reg(caller, EBX, last_t2);
            set_reg(caller, EDI, last_res);
        }

        let high_bit_set = (mask & 0x8000_0000) != 0;
        let last_eax = if high_bit_set { dst_off } else { mask };
        let last_trap = if high_bit_set { 0x498a0b } else { 0x498a91 };
        write_u32_le(base, src_slot, src_start.wrapping_add(bytes));
        write_u32_le(base, bit_slot, 0);

        set_reg(caller, EAX, last_eax);
        set_reg(caller, ESI, 64);
        set_reg(caller, FLAGS, ZF | PF);
        set_reg(caller, TRAP_VA, last_trap);
    }

    ticks as i32
}

/// `op = 4`: `0x5b8dc7` (`0x5b8dba` signed-byte string hash — ~12% CPU in Neighborhood).
fn string_hash<H: KernelHost>(caller: &mut H, budget: u32) -> i32 {
    let max_len = budget.min(4096);
    if max_len < 2 {
        return 0;
    }

    let mut ptr = get_reg(caller, EDX);
    let mut hash = get_reg(caller, EAX);
    let mut ch = get_reg(caller, ECX);

    let data = caller.k_mem();
    let mem_len = data.len();

    // Clamp max_len to safe readable memory (need ptr + count + 1 <= mem_len).
    if (ptr as usize) + 2 > mem_len {
        return 0;
    }
    let avail = ((mem_len - 1) - (ptr as usize)).min(max_len as usize) as u32;
    if avail < 2 {
        return 0;
    }

    let base = data.as_ptr();
    let mut shifted;
    let mut next_byte;
    let mut count = 0u32;

    unsafe {
        loop {
            let sx = (ch as u8) as i8 as i32 as u32;
            hash = hash.wrapping_add(sx).wrapping_mul(0x401);
            next_byte = u32::from(*base.add((ptr as usize) + 1));
            shifted = hash >> 6;
            hash ^= shifted;
            ptr = ptr.wrapping_add(1);
            ch = (sx & !0xff) | next_byte;
            count += 1;
            if count >= avail || next_byte == 0 {
                break;
            }
        }
    }

    // Match `flag_logic()` on `sign_byte(next_byte)`.
    let nb = next_byte as u8;
    let mut flags = 0u32;
    if nb == 0 {
        flags |= ZF;
    }
    if (nb & 0x80) != 0 {
        flags |= SF;
    }
    if (nb.count_ones() & 1) == 0 {
        flags |= PF;
    }

    set_reg(caller, EAX, hash);
    set_reg(caller, ECX, ch);
    set_reg(caller, EDX, ptr);
    set_reg(caller, ESI, shifted);
    set_reg(caller, FLAGS, flags);

    count as i32
}

/// `op = 5`: `0x00469792` (`thiscall(ecx, [esp+4])`, `ret 4`).
/// Scans 20-byte rect entries `[l, t, r, b, prio]` from `[ecx+0xc]..[ecx+0x10]`
/// and returns the first intersecting index `(p - begin) / 20`, or `-1`.
fn rect_scan_index<H: KernelHost>(caller: &mut H) -> i32 {
    let ecx = get_reg(caller, ECX);
    let esp = get_reg(caller, ESP);

    let data = caller.k_mem();
    let mem_len = data.len();

    if !within(esp, 8, mem_len) || !within(ecx, 20, mem_len) {
        return 0;
    }
    let base = data.as_ptr();
    let (ret_addr, rect_ptr, begin, end) = unsafe {
        (
            read_u32_le(base, esp),
            read_u32_le(base, esp.wrapping_add(4)),
            read_u32_le(base, ecx.wrapping_add(0x0c)),
            read_u32_le(base, ecx.wrapping_add(0x10)),
        )
    };
    if begin == end {
        set_reg(caller, EAX, u32::MAX);
        set_reg(caller, ACTUAL_RETURN, ret_addr);
        set_reg(caller, ESP, esp.wrapping_add(8));
        return 1;
    }
    if end < begin || (end - begin) % 20 != 0 || !within(begin, end - begin, mem_len) || !within(rect_ptr, 16, mem_len) {
        return 0;
    }

    let result: u32 = unsafe {
        let rl = read_u32_le(base, rect_ptr) as i32;
        let rt = read_u32_le(base, rect_ptr + 4) as i32;
        let rr = read_u32_le(base, rect_ptr + 8) as i32;
        let rb = read_u32_le(base, rect_ptr + 12) as i32;

        let mut p = begin;
        let mut found = u32::MAX;
        while p < end {
            let pb = read_u32_le(base, p + 12) as i32;
            if rt < pb {
                let pt = read_u32_le(base, p + 4) as i32;
                if rb > pt {
                    let pr = read_u32_le(base, p + 8) as i32;
                    if rl < pr {
                        let pl = read_u32_le(base, p) as i32;
                        if rr > pl {
                            found = (p - begin) / 20;
                            break;
                        }
                    }
                }
            }
            p += 20;
        }
        found
    };

    set_reg(caller, EAX, result);
    set_reg(caller, ACTUAL_RETURN, ret_addr);
    set_reg(caller, ESP, esp.wrapping_add(8));
    1
}

/// `op = 6`: `0x004697dd` (`thiscall(ecx, [esp+4])`, `ret 4`).
/// Top in-lot hotspot (~12-16% guest CPU): scans two 20-byte dirty/sprite rect
/// vectors (`[ecx+4]` and optional `[ecx+8]`), returning the first entry with
/// `prio == 0x7fffffff` or the last intersecting entry pointer (`0` if none).
fn rect_scan_last_or_max<H: KernelHost>(caller: &mut H) -> i32 {
    let ecx = get_reg(caller, ECX);
    let esp = get_reg(caller, ESP);

    let data = caller.k_mem();
    let mem_len = data.len();

    if !within(esp, 8, mem_len) || !within(ecx, 12, mem_len) {
        return 0;
    }
    let base = data.as_ptr();
    let (ret_addr, rect_ptr, vec1, vec2) = unsafe {
        (
            read_u32_le(base, esp),
            read_u32_le(base, esp.wrapping_add(4)),
            read_u32_le(base, ecx.wrapping_add(4)),
            read_u32_le(base, ecx.wrapping_add(8)),
        )
    };
    if !within(vec1, 8, mem_len) || !within(rect_ptr, 16, mem_len) {
        return 0;
    }
    let (b1, e1) = unsafe { (read_u32_le(base, vec1), read_u32_le(base, vec1 + 4)) };
    if b1 != e1 && (e1 < b1 || (e1 - b1) % 20 != 0 || !within(b1, e1 - b1, mem_len)) {
        return 0;
    }
    let (b2, e2) = if vec2 != 0 {
        if !within(vec2, 8, mem_len) {
            return 0;
        }
        let pair = unsafe { (read_u32_le(base, vec2), read_u32_le(base, vec2 + 4)) };
        if pair.0 != pair.1 && (pair.1 < pair.0 || (pair.1 - pair.0) % 20 != 0 || !within(pair.0, pair.1 - pair.0, mem_len)) {
            return 0;
        }
        pair
    } else {
        (0, 0)
    };

    let result: u32 = unsafe {
        let rl = read_u32_le(base, rect_ptr) as i32;
        let rt = read_u32_le(base, rect_ptr + 4) as i32;
        let rr = read_u32_le(base, rect_ptr + 8) as i32;
        let rb = read_u32_le(base, rect_ptr + 12) as i32;

        let mut last = 0u32;
        let mut early = false;

        let mut p = b1;
        while p < e1 {
            if rt < read_u32_le(base, p + 12) as i32
                && rb > read_u32_le(base, p + 4) as i32
                && rl < read_u32_le(base, p + 8) as i32
                && rr > read_u32_le(base, p) as i32
            {
                last = p;
                if read_u32_le(base, p + 16) == 0x7fff_ffff {
                    early = true;
                    break;
                }
            }
            p += 20;
        }

        if !early && b2 < e2 {
            let mut p = b2;
            while p < e2 {
                if rt < read_u32_le(base, p + 12) as i32
                    && rb > read_u32_le(base, p + 4) as i32
                    && rl < read_u32_le(base, p + 8) as i32
                    && rr > read_u32_le(base, p) as i32
                {
                    last = p;
                    if read_u32_le(base, p + 16) == 0x7fff_ffff {
                        break;
                    }
                }
                p += 20;
            }
        }
        last
    };

    set_reg(caller, EAX, result);
    set_reg(caller, ACTUAL_RETURN, ret_addr);
    set_reg(caller, ESP, esp.wrapping_add(8));
    1
}

/// Compute tight `[min_addr, span_len)` bounds for a 2D strided plane (supports negative pitch).
#[inline(always)]
fn plane_bounds(
    base: u32,
    pitch: i32,
    row_bytes: u32,
    height: u32,
    mem_len: usize,
) -> Option<(u32, u32)> {
    if height == 0 || row_bytes == 0 {
        return Some((base, 0));
    }
    let first = i64::from(base);
    let last = first.checked_add(i64::from(height - 1).checked_mul(i64::from(pitch))?)?;
    let min_addr = first.min(last);
    let max_end = first.max(last).checked_add(i64::from(row_bytes))?;
    if min_addr < 0 || max_end < min_addr || (max_end as u64) > (mem_len as u64) {
        return None;
    }
    Some((min_addr as u32, (max_end - min_addr) as u32))
}

/// `op = 7`: Whole-function replacement for `0x00498830` (`__fastcall`, `ret 0x1c`).
/// Signature:
///   ecx = dst_base (RGB565), edx = src_base (RGB565)
///   [esp+0x00] = ret_addr
///   [esp+0x04] = alpha_base (u8), [esp+0x08] = dst_pitch, [esp+0x0c] = src_pitch,
///   [esp+0x10] = alpha_pitch, [esp+0x14] = width, [esp+0x18] = height, [esp+0x1c] = alpha_bias.
/// Eliminates ~25% of in-lot / camera-pan guest CPU (`0x498ab6`, `0x4988c6`, `0x4989dc`, etc.)
/// using ARM64 NEON 16-pixel transparent-skip & opaque 32-byte memcpy fast-paths.
fn compositor_alpha_whole<H: KernelHost>(caller: &mut H) -> i32 {
    let dst_base = get_reg(caller, ECX);
    let src_base = get_reg(caller, EDX);
    let esp = get_reg(caller, ESP);

    let data = caller.k_mem_mut();
    let mem_len = data.len();

    if !within(esp, 0x20, mem_len) || !within(BLEND, 32768, mem_len) {
        return 0;
    }

    let base = data.as_mut_ptr();
    let (ret_addr, alpha_base, dst_pitch, src_pitch, alpha_pitch, width_i, height, alpha_bias) = unsafe {
        (
            read_u32_le(base, esp),
            read_u32_le(base, esp.wrapping_add(0x04)),
            read_u32_le(base, esp.wrapping_add(0x08)) as i32,
            read_u32_le(base, esp.wrapping_add(0x0c)) as i32,
            read_u32_le(base, esp.wrapping_add(0x10)) as i32,
            read_u32_le(base, esp.wrapping_add(0x14)) as i32,
            read_u32_le(base, esp.wrapping_add(0x18)),
            read_u32_le(base, esp.wrapping_add(0x1c)) as i32,
        )
    };

    if height == 0 {
        set_reg(caller, ACTUAL_RETURN, ret_addr);
        set_reg(caller, ESP, esp.wrapping_add(0x20));
        return 1;
    }
    if width_i <= 0 {
        return 0;
    }
    let width = width_i as u32;
    let Some(row_bytes_16) = width.checked_mul(2) else {
        return 0;
    };

    let Some((dst_min, dst_len)) = plane_bounds(dst_base, dst_pitch, row_bytes_16, height, mem_len)
    else {
        return 0;
    };
    let Some((src_min, src_len)) = plane_bounds(src_base, src_pitch, row_bytes_16, height, mem_len)
    else {
        return 0;
    };
    let Some((alpha_min, alpha_len)) =
        plane_bounds(alpha_base, alpha_pitch, width, height, mem_len)
    else {
        return 0;
    };

    if !disjoint(dst_min, dst_len, src_min, src_len)
        || !disjoint(dst_min, dst_len, alpha_min, alpha_len)
        || !disjoint(dst_min, dst_len, BLEND, 32768)
    {
        return 0;
    }

    unsafe {
        let blend_ptr = base.add(BLEND as usize);
        let w = width as usize;
        // Iterate bottom-up (y = height - 1 down to 0) to match 0x498830 exact row order.
        let mut y = height;
        while y > 0 {
            y -= 1;
            let yi = y as i64;
            let dst_off = (i64::from(dst_base) + yi * i64::from(dst_pitch)) as usize;
            let src_off = (i64::from(src_base) + yi * i64::from(src_pitch)) as usize;
            let alp_off = (i64::from(alpha_base) + yi * i64::from(alpha_pitch)) as usize;

            let dst_row = base.add(dst_off);
            let src_row = base.add(src_off);
            let alp_row = base.add(alp_off);

            let mut x = 0usize;
            #[cfg(target_arch = "aarch64")]
            if alpha_bias == 0 {
                use std::arch::aarch64::{vld1q_u8, vmaxvq_u8, vminvq_u8, vst1q_u8};
                while x + 16 <= w {
                    let va = vld1q_u8(alp_row.add(x));
                    if vmaxvq_u8(va) <= 7 {
                        // All 16 pixels transparent -> skip immediately.
                        x += 16;
                        continue;
                    }
                    if vminvq_u8(va) >= 248 {
                        // All 16 pixels opaque -> 32-byte NEON copy.
                        let sp = src_row.add(x * 2);
                        let dp = dst_row.add(x * 2);
                        vst1q_u8(dp, vld1q_u8(sp));
                        vst1q_u8(dp.add(16), vld1q_u8(sp.add(16)));
                        x += 16;
                        continue;
                    }
                    // Mixed span: handle 16 pixels scalar.
                    let end = x + 16;
                    while x < end {
                        let a = *alp_row.add(x);
                        if a >= 248 {
                            let sp = src_row.add(x * 2);
                            let dp = dst_row.add(x * 2);
                            *dp = *sp;
                            *dp.add(1) = *sp.add(1);
                        } else if a > 7 {
                            let sp = src_row.add(x * 2);
                            let dp = dst_row.add(x * 2);
                            let sv = u32::from(u16::from_le_bytes([*sp, *sp.add(1)]));
                            let dv = u32::from(u16::from_le_bytes([*dp, *dp.add(1)]));
                            let t1 = (u32::from(a) >> 3) << 5;
                            let (res, _, _, _) = blend_channels(blend_ptr, sv, dv, t1);
                            let b = (res as u16).to_le_bytes();
                            *dp = b[0];
                            *dp.add(1) = b[1];
                        }
                        x += 1;
                    }
                }
            }

            while x < w {
                let a = i32::from(*alp_row.add(x)) + alpha_bias;
                if a >= 248 {
                    let sp = src_row.add(x * 2);
                    let dp = dst_row.add(x * 2);
                    *dp = *sp;
                    *dp.add(1) = *sp.add(1);
                } else if a > 7 {
                    let sp = src_row.add(x * 2);
                    let dp = dst_row.add(x * 2);
                    let sv = u32::from(u16::from_le_bytes([*sp, *sp.add(1)]));
                    let dv = u32::from(u16::from_le_bytes([*dp, *dp.add(1)]));
                    let t1 = ((a as u32) >> 3) << 5;
                    let (res, _, _, _) = blend_channels(blend_ptr, sv, dv, t1);
                    let b = (res as u16).to_le_bytes();
                    *dp = b[0];
                    *dp.add(1) = b[1];
                }
                x += 1;
            }
        }
    }

    set_reg(caller, ACTUAL_RETURN, ret_addr);
    set_reg(caller, ESP, esp.wrapping_add(0x20));
    1
}

/// Fill `count` 16-bit RGB565 pixels at `dst` with `color` using 64-bit stores.
#[inline(always)]
unsafe fn fill_u16_span(mut dst: *mut u8, mut count: usize, color: u16) {
    let pair = u32::from(color) | (u32::from(color) << 16);
    let quad = u64::from(pair) | (u64::from(pair) << 32);
    let q_bytes = quad.to_le_bytes();
    while count >= 4 {
        std::ptr::copy_nonoverlapping(q_bytes.as_ptr(), dst, 8);
        dst = dst.add(8);
        count -= 4;
    }
    let c_bytes = color.to_le_bytes();
    while count > 0 {
        *dst = c_bytes[0];
        *dst.add(1) = c_bytes[1];
        dst = dst.add(2);
        count -= 1;
    }
}

/// `op = 8`: `0x6064b8 -> 0x6068ff` inside `0x00606395` (RLE8 8-bit palettized -> 16-bit RGB565 blitter).
/// Replaces the 4 scalar pixel loops (`0x606501`, `0x60666f`, `0x6066a6`, `0x606784`, `0x6067e7`, `0x6068cd`)
/// with span-clipped native Rust + 64-bit run fills and stack-cached L1 RGB565 palette.
fn rle8_blit_rgb565<H: KernelHost>(caller: &mut H) -> i32 {
    let ebp = get_reg(caller, EBP);
    let ebx = get_reg(caller, EBX);
    let edi = get_reg(caller, EDI);

    let data = caller.k_mem_mut();
    let mem_len = data.len();

    if ebp < 0x28 || !within(ebp - 0x28, 0x28, mem_len) || !within(edi, 0x24, mem_len) {
        return rle8_fb(0);
    }

    let base = data.as_mut_ptr();
    let compression = unsafe { read_u32_le(base, edi.wrapping_add(0x1e)) };
    if compression != 1 {
        // Matches `cmp [edi+0x1e], 1; jne 0x6068ff` -> skip blit and jump straight to Unlock.
        RLE8_OK.fetch_add(1, Ordering::Relaxed);
        return 1;
    }

    let (clipped, mut row_ptr, stride_px, this_ptr, dst_origin, clip_l, clip_t, clip_r, clip_b) =
        unsafe {
            (
                *base.add((ebp - 0x01) as usize),
                read_u32_le(base, ebp - 0x08),
                read_u32_le(base, ebp - 0x10) as i32,
                read_u32_le(base, ebp - 0x14),
                read_u32_le(base, ebp - 0x28),
                read_u32_le(base, ebp - 0x0c) as i32,
                read_u32_le(base, ebp - 0x18) as i32,
                read_u32_le(base, ebp - 0x20) as i32,
                read_u32_le(base, ebp - 0x1c) as i32,
            )
        };

    if !within(this_ptr, 0x2c, mem_len) {
        return rle8_fb(1);
    }
    let (pal_ptr, bmp_height, transp_idx) = unsafe {
        (
            read_u32_le(base, this_ptr.wrapping_add(0x08)),
            read_u32_le(base, this_ptr.wrapping_add(0x24)) as i32,
            read_u32_le(base, this_ptr.wrapping_add(0x28)),
        )
    };
    if !within(pal_ptr, 256 * 4, mem_len) {
        return rle8_fb(2);
    }

    // Cache 256-entry RGB565 palette on stack (512 bytes in L1).
    let mut pal = [0u16; 256];
    unsafe {
        let p = base.add(pal_ptr as usize);
        for (i, slot) in pal.iter_mut().enumerate() {
            let off = i * 4;
            *slot = u16::from_le_bytes([*p.add(off), *p.add(off + 1)]);
        }
    }

    let mut src = ebx;
    let stride_bytes = stride_px.wrapping_mul(2) as u32;
    let has_transp = transp_idx != 0xffff_ffff;
    let transp_u8 = transp_idx as u8;
    let mut ops = 0u32;

    if clipped == 0 {
        let mut cur_dst = row_ptr;
        loop {
            ops += 1;
            if ops > 1_000_000 || !within(src, 2, mem_len) {
                return rle8_fb(3);
            }
            let (b0, b1) = unsafe { (*base.add(src as usize), *base.add((src + 1) as usize)) };
            src = src.wrapping_add(2);

            if b0 != 0 {
                // Encoded run: `b0` pixels of palette index `b1`.
                let n = usize::from(b0);
                let byte_len = (n * 2) as u32;
                if !has_transp || b1 != transp_u8 {
                    if !within(cur_dst, byte_len, mem_len) {
                        return rle8_fb(4);
                    }
                    unsafe {
                        fill_u16_span(base.add(cur_dst as usize), n, pal[usize::from(b1)]);
                    }
                }
                cur_dst = cur_dst.wrapping_add(byte_len);
            } else {
                match b1 {
                    0 => {
                        // End of line
                        row_ptr = row_ptr.wrapping_add(stride_bytes);
                        cur_dst = row_ptr;
                    }
                    1 => {
                        // End of bitmap
                        RLE8_OK.fetch_add(1, Ordering::Relaxed);
                        return 1;
                    }
                    2 => {
                        // Delta (dx, dy)
                        if !within(src, 2, mem_len) {
                            return rle8_fb(5);
                        }
                        let (dx, dy) = unsafe {
                            (
                                i32::from(*base.add(src as usize)),
                                i32::from(*base.add((src + 1) as usize)),
                            )
                        };
                        src = src.wrapping_add(2);
                        let dy_px = dy.wrapping_mul(stride_px);
                        cur_dst = cur_dst.wrapping_add(dx.wrapping_add(dy_px).wrapping_mul(2) as u32);
                        row_ptr = row_ptr.wrapping_add(dy_px.wrapping_mul(2) as u32);
                    }
                    n_u8 => {
                        // Absolute mode: `n_u8` literal indices (+ pad byte if odd)
                        let n = usize::from(n_u8);
                        let pad = n & 1;
                        if !within(src, (n + pad) as u32, mem_len)
                            || !within(cur_dst, (n * 2) as u32, mem_len)
                        {
                            return rle8_fb(6);
                        }
                        unsafe {
                            let sp = base.add(src as usize);
                            let mut dp = base.add(cur_dst as usize);
                            if !has_transp {
                                for i in 0..n {
                                    let c = pal[usize::from(*sp.add(i))].to_le_bytes();
                                    *dp = c[0];
                                    *dp.add(1) = c[1];
                                    dp = dp.add(2);
                                }
                            } else {
                                for i in 0..n {
                                    let idx = *sp.add(i);
                                    if idx != transp_u8 {
                                        let c = pal[usize::from(idx)].to_le_bytes();
                                        *dp = c[0];
                                        *dp.add(1) = c[1];
                                    }
                                    dp = dp.add(2);
                                }
                            }
                        }
                        src = src.wrapping_add((n + pad) as u32);
                        cur_dst = cur_dst.wrapping_add((n * 2) as u32);
                    }
                }
            }
        }
    } else {
        // Clipped path (`0x606649..0x6068fa`)
        let mut x: i32 = 0;
        let mut y: i32 = bmp_height.wrapping_sub(1);
        let mut cur_dst = row_ptr;

        loop {
            ops += 1;
            if ops > 1_000_000 || !within(src, 2, mem_len) {
                return rle8_fb(7);
            }
            let (b0, b1) = unsafe { (*base.add(src as usize), *base.add((src + 1) as usize)) };
            src = src.wrapping_add(2);

            if b0 != 0 {
                let n = i32::from(b0);
                if y >= clip_t && y < clip_b {
                    let lo = x.max(clip_l);
                    let hi = x.wrapping_add(n).min(clip_r);
                    if lo < hi {
                        let vis = (hi - lo) as usize;
                        let byte_len = (vis * 2) as u32;
                        if !has_transp || b1 != transp_u8 {
                            if !within(cur_dst, byte_len, mem_len) {
                                return rle8_fb(8);
                            }
                            unsafe {
                                fill_u16_span(base.add(cur_dst as usize), vis, pal[usize::from(b1)]);
                            }
                        }
                        cur_dst = cur_dst.wrapping_add(byte_len);
                    }
                }
                x = x.wrapping_add(n);
            } else {
                match b1 {
                    0 => {
                        // End of line
                        if y >= clip_t && y < clip_b {
                            row_ptr = row_ptr.wrapping_add(stride_bytes);
                            cur_dst = row_ptr;
                        }
                        y = y.wrapping_sub(1);
                        x = 0;
                    }
                    1 => {
                        // End of bitmap
                        RLE8_OK.fetch_add(1, Ordering::Relaxed);
                        return 1;
                    }
                    2 => {
                        // Delta (dx, dy)
                        if !within(src, 2, mem_len) {
                            return rle8_fb(7);
                        }
                        let (dx, dy) = unsafe {
                            (
                                i32::from(*base.add(src as usize)),
                                i32::from(*base.add((src + 1) as usize)),
                            )
                        };
                        src = src.wrapping_add(2);
                        x = x.wrapping_add(dx);
                        y = y.wrapping_sub(dy);
                        if y >= clip_t && y < clip_b {
                            let row_off = y.wrapping_mul(stride_px).wrapping_add(clip_l).wrapping_mul(2);
                            row_ptr = dst_origin.wrapping_add(row_off as u32);
                            if x >= clip_l && x < clip_r {
                                cur_dst = row_ptr.wrapping_add(x.wrapping_sub(clip_l).wrapping_mul(2) as u32);
                            }
                        }
                    }
                    n_u8 => {
                        // Absolute mode
                        let n = i32::from(n_u8);
                        let n_u = n as usize;
                        let pad = n_u & 1;
                        if !within(src, (n_u + pad) as u32, mem_len) {
                            return rle8_fb(9);
                        }
                        if y >= clip_t && y < clip_b {
                            let lo = x.max(clip_l);
                            let hi = x.wrapping_add(n).min(clip_r);
                            if lo < hi {
                                let start_i = (lo - x) as usize;
                                let vis = (hi - lo) as usize;
                                let byte_len = (vis * 2) as u32;
                                if !within(cur_dst, byte_len, mem_len) {
                                    return rle8_fb(9);
                                }
                                unsafe {
                                    let sp = base.add((src as usize) + start_i);
                                    let mut dp = base.add(cur_dst as usize);
                                    if !has_transp {
                                        for i in 0..vis {
                                            let c = pal[usize::from(*sp.add(i))].to_le_bytes();
                                            *dp = c[0];
                                            *dp.add(1) = c[1];
                                            dp = dp.add(2);
                                        }
                                    } else {
                                        for i in 0..vis {
                                            let idx = *sp.add(i);
                                            if idx != transp_u8 {
                                                let c = pal[usize::from(idx)].to_le_bytes();
                                                *dp = c[0];
                                                *dp.add(1) = c[1];
                                            }
                                            dp = dp.add(2);
                                        }
                                    }
                                }
                                cur_dst = cur_dst.wrapping_add(byte_len);
                            }
                        }
                        x = x.wrapping_add(n);
                        src = src.wrapping_add((n_u + pad) as u32);
                    }
                }
            }
        }
    }
}

/// `op = 9`: `0x60aad3 -> 0x60ab6c` inside `0x0060a98a` (1bpp Bitmap Font Glyph -> RGB565 blitter).
/// Eliminates per-pixel calls to `0x6094eb` (`GetGlyphPixel`), `0x609342` (`GetGlyphBitmapPtr`),
/// and `0x609589` (`IsDBCS`) — previously ~9% of in-lot guest CPU.
fn bitmap_font_glyph_blit<H: KernelHost>(caller: &mut H) -> i32 {
    const G_LANGUAGE: u32 = 0x6ff420;
    let ebp = get_reg(caller, EBP);
    let ebx = get_reg(caller, EBX);
    let esi = get_reg(caller, ESI);
    let edi = get_reg(caller, EDI);

    let data = caller.k_mem_mut();
    let mem_len = data.len();

    if ebp < 0x2c
        || !within(ebp - 0x2c, 0x48, mem_len)
        || !within(G_LANGUAGE, 4, mem_len)
        || !within(esi, 0x20, mem_len)
        || !within(edi, 0x3c, mem_len)
    {
        return 0;
    }

    let base = data.as_mut_ptr();
    let lang = unsafe { read_u32_le(base, G_LANGUAGE) };
    // Fall back on CJK DBCS languages (JP=15, SC=17, TC=18, KR=20); Thai (19) and English are single-byte.
    if matches!(lang, 15 | 17 | 18 | 20) {
        return 0;
    }

    let (cluster_idx, glyph_w, glyph_h, surf_w, surf_h, base_x, base_y, has_bg, bg_color) = unsafe {
        (
            read_u32_le(base, ebp - 0x04),
            read_u32_le(base, ebp - 0x18) as i32,
            read_u32_le(base, ebp - 0x14) as i32,
            read_u32_le(base, ebp - 0x24) as i32,
            read_u32_le(base, ebp - 0x28) as i32,
            read_u32_le(base, ebp + 0x0c) as i32,
            read_u32_le(base, ebp + 0x10) as i32,
            *base.add((ebp + 0x18) as usize),
            read_u16_le(base, ebp - 0x2c) as u16,
        )
    };

    if glyph_w <= 0 || glyph_h <= 0 {
        return 1;
    }

    let entry_addr = ebx.wrapping_add(cluster_idx);
    if !within(entry_addr, 0x10, mem_len) {
        return 0;
    }
    let (ch, dx, dy) = unsafe {
        (
            u32::from(*base.add((entry_addr + 0x08) as usize)),
            i32::from(*base.add((entry_addr + 0x0b) as usize) as i8),
            i32::from(*base.add((entry_addr + 0x0e) as usize) as i8),
        )
    };

    let (fg_color, font_holder, dst_bits, dst_stride_px) = unsafe {
        (
            read_u16_le(base, esi.wrapping_add(0x14)) as u16,
            read_u32_le(base, esi.wrapping_add(0x1c)),
            read_u32_le(base, edi.wrapping_add(0x34)),
            read_u32_le(base, edi.wrapping_add(0x38)) as i32,
        )
    };
    if !within(font_holder, 4, mem_len) {
        return 0;
    }
    let font = unsafe { read_u32_le(base, font_holder) };
    if !within(font, 0x34, mem_len) {
        return 0;
    }

    let (font_valid, glyph_table, font_w, font_h, glyph_stride, top_pad) = unsafe {
        (
            read_u32_le(base, font),
            read_u32_le(base, font.wrapping_add(0x04)),
            read_u32_le(base, font.wrapping_add(0x08)) as i32,
            read_u32_le(base, font.wrapping_add(0x0c)) as i32,
            read_u32_le(base, font.wrapping_add(0x20)),
            read_u32_le(base, font.wrapping_add(0x2c)) as i32,
        )
    };
    if font_valid == 0 || font_w <= 0 || font_h <= 0 {
        return 1;
    }

    let ox = dx.wrapping_add(base_x);
    let oy = dy.wrapping_add(base_y);
    let gx0 = 0.max(-ox);
    let gx1 = glyph_w.min(font_w).min(surf_w.wrapping_sub(ox));
    let gy0 = 0.max(top_pad).max(-oy);
    let gy1 = glyph_h.min(top_pad.wrapping_add(font_h)).min(surf_h.wrapping_sub(oy));
    if gx0 >= gx1 || gy0 >= gy1 {
        return 1;
    }

    let row_bytes = (font_w + 7) / 8;
    let glyph_base = glyph_table.wrapping_add(glyph_stride.wrapping_mul(ch));
    let glyph_needed = ((gy1 - top_pad) as u32).saturating_mul(row_bytes as u32);
    if !within(glyph_base, glyph_needed, mem_len) {
        return 0;
    }

    // Verify destination span bounds across all visible rows before writing.
    let first_py = oy + gy0;
    let last_py = oy + gy1 - 1;
    let min_px = ox + gx0;
    let max_px_end = ox + gx1;
    let idx_a = i64::from(first_py) * i64::from(dst_stride_px);
    let idx_b = i64::from(last_py) * i64::from(dst_stride_px);
    let min_off = i64::from(dst_bits) + (idx_a.min(idx_b) + i64::from(min_px)) * 2;
    let max_end = i64::from(dst_bits) + (idx_a.max(idx_b) + i64::from(max_px_end)) * 2;
    if min_off < 0 || max_end < min_off || (max_end as u64) > (mem_len as u64) {
        return 0;
    }

    let color_bytes = (if has_bg != 0 { bg_color } else { fg_color }).to_le_bytes();
    unsafe {
        for gy in gy0..gy1 {
            let ry = gy - top_pad;
            let src_row = base.add(glyph_base.wrapping_add((ry * row_bytes) as u32) as usize);
            let py = oy + gy;
            let dst_row = base.add(
                dst_bits.wrapping_add(((py * dst_stride_px + ox) * 2) as u32) as usize,
            );
            for gx in gx0..gx1 {
                let byte = *src_row.add((gx >> 3) as usize);
                if (byte & (0x80u8 >> (gx & 7))) != 0 {
                    let dp = dst_row.add((gx as usize) * 2);
                    *dp = color_bytes[0];
                    *dp.add(1) = color_bytes[1];
                }
            }
        }
    }
    1
}

struct NativeMp3State {
    decoder: Box<dyn AudioDecoder>,
    just_reset: bool,
    last_used: u64,
}

struct Mp3DecoderPool {
    entries: HashMap<u32, NativeMp3State>,
    tick: u64,
}

impl Mp3DecoderPool {
    fn new() -> Self {
        Self {
            entries: HashMap::new(),
            tick: 0,
        }
    }

    fn get_or_create(&mut self, this_ptr: u32) -> Option<&mut NativeMp3State> {
        self.tick = self.tick.wrapping_add(1);
        let now = self.tick;
        if !self.entries.contains_key(&this_ptr) {
            if self.entries.len() >= 16 {
                if let Some(&oldest) = self
                    .entries
                    .iter()
                    .min_by_key(|(_, v)| v.last_used)
                    .map(|(k, _)| k)
                {
                    self.entries.remove(&oldest);
                }
            }
            let mut params = AudioCodecParameters::new();
            params.for_codec(CODEC_ID_MP3);
            let decoder = symphonia::default::get_codecs()
                .make_audio_decoder(&params, &Default::default())
                .ok()?;
            self.entries.insert(
                this_ptr,
                NativeMp3State {
                    decoder,
                    just_reset: true,
                    last_used: now,
                },
            );
        }
        let st = self.entries.get_mut(&this_ptr)?;
        st.last_used = now;
        Some(st)
    }
}

static MP3_POOL: OnceLock<Mutex<Mp3DecoderPool>> = OnceLock::new();

/// `op = 10`: Whole-function replacement for `0x0062f56b` (`CMpegLayer3::DecodeFrame(out_pcm_buf)`).
/// Offloads the entire guest `LBMPEG` software MP3 decoder (`0x62cxxx..0x631xxx`, ~30% of panning CPU)
/// to native Rust `symphonia` (`MpaDecoder`) while preserving per-instance MP3 bit reservoir state.
fn mp3_decode_frame<H: KernelHost>(caller: &mut H) -> i32 {
    let this_ptr = get_reg(caller, ECX);
    let esp = get_reg(caller, ESP);

    let data = caller.k_mem_mut();
    let mem_len = data.len();

    if !within(esp, 8, mem_len) || !within(this_ptr, 0x4a60, mem_len) {
        MP3_FALLBACK.fetch_add(1, Ordering::Relaxed);
        return 0;
    }

    let base = data.as_mut_ptr();
    let (ret_addr, out_pcm_buf, pcm_frame_bytes, frame_payload_bytes, frame_start, skip_samples) =
        unsafe {
            (
                read_u32_le(base, esp),
                read_u32_le(base, esp.wrapping_add(4)),
                read_u32_le(base, this_ptr.wrapping_add(0x248c)),
                read_u32_le(base, this_ptr.wrapping_add(0x2498)),
                read_u32_le(base, this_ptr.wrapping_add(0x24a4)),
                read_u32_le(base, this_ptr.wrapping_add(0x4a58)) as i32,
            )
        };

    let Some(frame_len) = frame_payload_bytes.checked_add(4) else {
        MP3_FALLBACK.fetch_add(1, Ordering::Relaxed);
        return 0;
    };
    if !(4..=4096).contains(&frame_len)
        || pcm_frame_bytes == 0
        || pcm_frame_bytes > 4608
        || (pcm_frame_bytes & 1) != 0
        || !within(frame_start, frame_len, mem_len)
        || !within(out_pcm_buf, pcm_frame_bytes, mem_len)
    {
        MP3_FALLBACK.fetch_add(1, Ordering::Relaxed);
        return 0;
    }

    let frame_slice =
        unsafe { std::slice::from_raw_parts(base.add(frame_start as usize), frame_len as usize) };
    if frame_slice[0] != 0xff || (frame_slice[1] & 0xe0) != 0xe0 {
        MP3_FALLBACK.fetch_add(1, Ordering::Relaxed);
        return 0;
    }

    let pool = MP3_POOL.get_or_init(|| Mutex::new(Mp3DecoderPool::new()));
    let mut guard = pool.lock().unwrap();
    let Some(state) = guard.get_or_create(this_ptr) else {
        MP3_FALLBACK.fetch_add(1, Ordering::Relaxed);
        return 0;
    };

    // Only reset Symphonia's bit reservoir & synthesis filterbank when `CMpegBase::Open`
    // starts/seeks a new stream (`skip_samples > 0` on the first frame after Open).
    if skip_samples > 0 {
        if !state.just_reset {
            state.decoder.reset();
            state.just_reset = true;
            MP3_RESETS.fetch_add(1, Ordering::Relaxed);
        }
    } else {
        state.just_reset = false;
    }

    let packet = Packet::new(0, Default::default(), Default::default(), frame_slice);
    let audio = match state.decoder.decode(&packet) {
        Ok(audio) => audio,
        Err(_) => {
            MP3_FALLBACK.fetch_add(1, Ordering::Relaxed);
            return 0;
        }
    };

    let n_samples = audio.samples_interleaved();
    if n_samples * 2 != pcm_frame_bytes as usize || n_samples > 2304 {
        MP3_FALLBACK.fetch_add(1, Ordering::Relaxed);
        return 0;
    }

    let mut pcm = [0i16; 2304];
    audio.copy_to_slice_interleaved(&mut pcm[..n_samples]);
    drop(guard);

    if pcm[..n_samples].iter().any(|&s| s != 0) {
        MP3_NONZERO.fetch_add(1, Ordering::Relaxed);
    }

    unsafe {
        let dst = base.add(out_pcm_buf as usize);
        #[cfg(target_endian = "little")]
        {
            std::ptr::copy_nonoverlapping(
                pcm.as_ptr() as *const u8,
                dst,
                pcm_frame_bytes as usize,
            );
        }
        #[cfg(not(target_endian = "little"))]
        {
            for (i, &s) in pcm[..n_samples].iter().enumerate() {
                let b = s.to_le_bytes();
                *dst.add(i * 2) = b[0];
                *dst.add(i * 2 + 1) = b[1];
            }
        }
    }

    MP3_OK.fetch_add(1, Ordering::Relaxed);
    set_reg(caller, EAX, 0);
    set_reg(caller, ACTUAL_RETURN, ret_addr);
    set_reg(caller, ESP, esp.wrapping_add(8));
    1
}

/// `op = 11`: `0x5f7cc6 -> 0x5f7d20` inside `0x005f7b85` (`cHitMp3DecoderDataSource::Read`).
/// De-interleaves `edi` `i16` PCM samples across `eax` channels from `[esi+0x1244]` into
/// `out_ch_ptrs[0..eax]` in native Rust (eliminating `0x5f7cff` 2.65%).
fn mp3_deinterleave_pcm<H: KernelHost>(caller: &mut H) -> i32 {
    let esi = get_reg(caller, ESI);
    let channels = get_reg(caller, EAX) as i32;
    let count = get_reg(caller, EDI) as i32;
    let ebp = get_reg(caller, EBP);

    if !matches!(channels, 1 | 2) || count <= 0 || ebp < 0x10 {
        return 0;
    }

    let data = caller.k_mem_mut();
    let mem_len = data.len();

    if !within(ebp - 0x10, 0x1c, mem_len) || !within(esi, 0x4a58, mem_len) {
        return 0;
    }

    let base = data.as_mut_ptr();
    let (out_ch_ptrs, dst_off, src_off) = unsafe {
        (
            read_u32_le(base, ebp.wrapping_add(0x08)),
            read_u32_le(base, ebp.wrapping_sub(0x08)) as i32,
            read_u32_le(base, esi.wrapping_add(0x4a54)) as i32,
        )
    };
    if dst_off < 0 || src_off < 0 || !within(out_ch_ptrs, (channels as u32) * 4, mem_len) {
        return 0;
    }

    let ch_u = channels as u32;
    let cnt_u = count as u32;
    let src_start = esi
        .wrapping_add(0x1244)
        .wrapping_add((src_off as u32).wrapping_mul(ch_u).wrapping_mul(2));
    let src_bytes = cnt_u.wrapping_mul(ch_u).wrapping_mul(2);
    if !within(src_start, src_bytes, mem_len) {
        return 0;
    }

    let dst_bytes = cnt_u.wrapping_mul(2);
    let dst_byte_off = (dst_off as u32).wrapping_mul(2);

    if channels == 1 {
        let ch0 = unsafe { read_u32_le(base, out_ch_ptrs) };
        if ch0 != 0 {
            let dst0 = ch0.wrapping_add(dst_byte_off);
            if !within(dst0, dst_bytes, mem_len) || !disjoint(src_start, src_bytes, dst0, dst_bytes)
            {
                return 0;
            }
            unsafe {
                std::ptr::copy_nonoverlapping(
                    base.add(src_start as usize),
                    base.add(dst0 as usize),
                    dst_bytes as usize,
                );
            }
        }
    } else {
        let (ch0, ch1) = unsafe {
            (
                read_u32_le(base, out_ch_ptrs),
                read_u32_le(base, out_ch_ptrs.wrapping_add(4)),
            )
        };
        let d0 = if ch0 != 0 {
            let addr = ch0.wrapping_add(dst_byte_off);
            if !within(addr, dst_bytes, mem_len) || !disjoint(src_start, src_bytes, addr, dst_bytes)
            {
                return 0;
            }
            Some(addr)
        } else {
            None
        };
        let d1 = if ch1 != 0 {
            let addr = ch1.wrapping_add(dst_byte_off);
            if !within(addr, dst_bytes, mem_len) || !disjoint(src_start, src_bytes, addr, dst_bytes)
            {
                return 0;
            }
            Some(addr)
        } else {
            None
        };

        unsafe {
            let sp = base.add(src_start as usize);
            let n = cnt_u as usize;
            match (d0, d1) {
                (Some(a0), Some(a1)) => {
                    let p0 = base.add(a0 as usize);
                    let p1 = base.add(a1 as usize);
                    for i in 0..n {
                        let s = sp.add(i * 4);
                        *p0.add(i * 2) = *s;
                        *p0.add(i * 2 + 1) = *s.add(1);
                        *p1.add(i * 2) = *s.add(2);
                        *p1.add(i * 2 + 1) = *s.add(3);
                    }
                }
                (Some(a0), None) => {
                    let p0 = base.add(a0 as usize);
                    for i in 0..n {
                        let s = sp.add(i * 4);
                        *p0.add(i * 2) = *s;
                        *p0.add(i * 2 + 1) = *s.add(1);
                    }
                }
                (None, Some(a1)) => {
                    let p1 = base.add(a1 as usize);
                    for i in 0..n {
                        let s = sp.add(i * 4 + 2);
                        *p1.add(i * 2) = *s;
                        *p1.add(i * 2 + 1) = *s.add(1);
                    }
                }
                (None, None) => {}
            }
        }
    }

    set_reg(caller, EBX, 0);
    1
}

/// `op = 12`: Whole-function replacement for `0x0049db98` (172 bytes, `__fastcall`, `ret 0x14`).
/// Isometric floor-tile textured span blitter (`0x49dbe0` loop): steps two 8.8 fixed-point DDA
/// iterators and copies 8 bytes of RGB565 color + 8 bytes of Z-buffer per step.
fn iso_floor_span<H: KernelHost>(caller: &mut H) -> i32 {
    const G_COLOR_PITCH: u32 = 0x6f0bbc;
    const G_COLOR_BASE: u32 = 0x6f0bcc;
    const G_Z_BASE: u32 = 0x6f0bd0;
    const G_Z_PITCH: u32 = 0x6f0bd4;

    let x = get_reg(caller, ECX) as i32;
    let y = get_reg(caller, EDX) as i32;
    let esp = get_reg(caller, ESP);

    let data = caller.k_mem_mut();
    let mem_len = data.len();

    if !within(esp, 0x18, mem_len) || !within(G_COLOR_PITCH, 0x20, mem_len) {
        return 0;
    }

    let base = data.as_mut_ptr();
    let (ret_addr, count, tex_rows, dda_u_ptr, dda_v_ptr, z_src_ptr) = unsafe {
        (
            read_u32_le(base, esp),
            read_u32_le(base, esp.wrapping_add(0x04)) as i32,
            read_u32_le(base, esp.wrapping_add(0x08)),
            read_u32_le(base, esp.wrapping_add(0x0c)),
            read_u32_le(base, esp.wrapping_add(0x10)),
            read_u32_le(base, esp.wrapping_add(0x14)),
        )
    };

    if count <= 0 {
        set_reg(caller, ACTUAL_RETURN, ret_addr);
        set_reg(caller, ESP, esp.wrapping_add(0x18));
        return 1;
    }

    if !within(dda_u_ptr, 8, mem_len)
        || !within(dda_v_ptr, 8, mem_len)
        || !within(z_src_ptr, 8, mem_len)
    {
        return 0;
    }

    let (color_pitch, color_base, z_base, z_pitch, u0, u_step, v0, v_step) = unsafe {
        (
            read_u32_le(base, G_COLOR_PITCH) as i32,
            read_u32_le(base, G_COLOR_BASE),
            read_u32_le(base, G_Z_BASE),
            read_u32_le(base, G_Z_PITCH) as i32,
            read_u32_le(base, dda_u_ptr) as i32,
            read_u32_le(base, dda_u_ptr.wrapping_add(4)) as i32,
            read_u32_le(base, dda_v_ptr) as i32,
            read_u32_le(base, dda_v_ptr.wrapping_add(4)) as i32,
        )
    };

    let dst_color_start = color_base
        .wrapping_add(y.wrapping_mul(color_pitch) as u32)
        .wrapping_add(x.wrapping_mul(2) as u32);
    let dst_z_start = z_base
        .wrapping_add(y.wrapping_mul(z_pitch) as u32)
        .wrapping_add(x.wrapping_mul(2) as u32);

    let count_u = count as u32;
    let Some((dc_min, dc_len)) =
        plane_bounds(dst_color_start, color_pitch, 8, count_u, mem_len)
    else {
        return 0;
    };
    let Some((dz_min, dz_len)) = plane_bounds(dst_z_start, z_pitch, 8, count_u, mem_len) else {
        return 0;
    };
    if !disjoint(dc_min, dc_len, dda_u_ptr, 8)
        || !disjoint(dc_min, dc_len, dda_v_ptr, 8)
        || !disjoint(dz_min, dz_len, dda_u_ptr, 8)
        || !disjoint(dz_min, dz_len, dda_v_ptr, 8)
    {
        return 0;
    }

    // Pre-validate texture row pointers and source spans before mutating guest memory.
    let mut u_chk = u0;
    let mut v_chk = v0;
    let mut par_chk = (y.wrapping_add(count)) & 1;
    for _ in 0..count_u {
        let ui = u_chk >> 8;
        let vi = v_chk >> 8;
        u_chk = u_chk.wrapping_add(u_step);
        v_chk = v_chk.wrapping_add(v_step);
        let rp_addr = tex_rows.wrapping_add((vi as u32).wrapping_mul(4));
        if !within(rp_addr, 4, mem_len) {
            return 0;
        }
        let row = unsafe { read_u32_le(base, rp_addr) };
        let tex_addr = row.wrapping_add(((par_chk + ui * 2) as u32).wrapping_mul(8));
        if !within(tex_addr, 8, mem_len) {
            return 0;
        }
        par_chk ^= 1;
    }

    unsafe {
        let z0 = read_u32_le(base, z_src_ptr);
        let z1 = read_u32_le(base, z_src_ptr.wrapping_add(4));
        let mut u_cur = u0;
        let mut v_cur = v0;
        let mut parity = (y.wrapping_add(count)) & 1;
        let mut dc = dst_color_start;
        let mut dz = dst_z_start;

        for _ in 0..count_u {
            let ui = u_cur >> 8;
            let vi = v_cur >> 8;
            u_cur = u_cur.wrapping_add(u_step);
            v_cur = v_cur.wrapping_add(v_step);
            let row = read_u32_le(base, tex_rows.wrapping_add((vi as u32).wrapping_mul(4)));
            let tex_addr = row.wrapping_add(((parity + ui * 2) as u32).wrapping_mul(8));
            std::ptr::copy_nonoverlapping(base.add(tex_addr as usize), base.add(dc as usize), 8);
            write_u32_le(base, dz, z0);
            write_u32_le(base, dz.wrapping_add(4), z1);
            parity ^= 1;
            dc = dc.wrapping_add(color_pitch as u32);
            dz = dz.wrapping_add(z_pitch as u32);
        }

        write_u32_le(base, dda_u_ptr, u_cur as u32);
        write_u32_le(base, dda_v_ptr, v_cur as u32);
    }

    set_reg(caller, ACTUAL_RETURN, ret_addr);
    set_reg(caller, ESP, esp.wrapping_add(0x18));
    1
}

/// `op = 13`: Whole-function replacement for `0x0058757c` (63 bytes, `__thiscall`, `ret`).
/// `hashtable_iterator::operator++()`: advances linked-list node `[ecx]`, or re-hashes the
/// current node's key string (`[node+8]`) and scans `[table+4]..[table+8]` for the next
/// non-null bucket. Eliminates ~15.2% of panning Guest CPU (`0x58757c`/`0x58759d`/`0x5875bb`/`0x4096c2`/`0x5b8dba`).
fn hash_iter_next<H: KernelHost>(caller: &mut H) -> i32 {
    let iter = get_reg(caller, ECX);
    let esp = get_reg(caller, ESP);

    let data = caller.k_mem_mut();
    let mem_len = data.len();

    if !within(esp, 4, mem_len) || !within(iter, 8, mem_len) {
        return 0;
    }

    let base = data.as_mut_ptr();
    let (ret_addr, node) = unsafe { (read_u32_le(base, esp), read_u32_le(base, iter)) };
    if !within(node, 12, mem_len) {
        return 0;
    }

    let next = unsafe { read_u32_le(base, node) };
    if next != 0 {
        unsafe { write_u32_le(base, iter, next) };
        set_reg(caller, EAX, iter);
        set_reg(caller, ACTUAL_RETURN, ret_addr);
        set_reg(caller, ESP, esp.wrapping_add(4));
        return 1;
    }

    // Current bucket chain ended: compute current bucket index via 0x5b8dba string hash on [node+8].
    let table = unsafe { read_u32_le(base, iter.wrapping_add(4)) };
    if !within(table, 12, mem_len) {
        return 0;
    }
    let (begin, end, str_ptr) = unsafe {
        (
            read_u32_le(base, table.wrapping_add(4)),
            read_u32_le(base, table.wrapping_add(8)),
            read_u32_le(base, node.wrapping_add(8)),
        )
    };
    if end < begin || ((end - begin) & 3) != 0 {
        return 0;
    }
    let count = (end - begin) >> 2;
    if count == 0 || !within(begin, end - begin, mem_len) || !within(str_ptr, 1, mem_len) {
        return 0;
    }

    // Compute exact `0x5b8dba` signed-byte hash (capped at 4096 bytes for safety).
    let max_scan = (mem_len - (str_ptr as usize)).min(4096);
    let mut hash = 0u32;
    let mut terminated = false;
    unsafe {
        let sp = base.add(str_ptr as usize);
        for i in 0..max_scan {
            let b = *sp.add(i);
            if b == 0 {
                terminated = true;
                break;
            }
            let sx = (b as i8) as i32 as u32;
            hash = hash.wrapping_add(sx).wrapping_mul(0x401);
            hash ^= hash >> 6;
        }
    }
    if !terminated {
        return 0;
    }
    let t1 = hash.wrapping_mul(9);
    let final_hash = (t1 ^ (t1 >> 11)).wrapping_mul(0x8001);
    let mut idx = (final_hash % count).wrapping_add(1);

    let mut found = 0u32;
    unsafe {
        while idx < count {
            let b = read_u32_le(base, begin.wrapping_add(idx.wrapping_mul(4)));
            if b != 0 {
                found = b;
                break;
            }
            idx += 1;
        }
        write_u32_le(base, iter, found);
    }

    set_reg(caller, EAX, iter);
    set_reg(caller, ACTUAL_RETURN, ret_addr);
    set_reg(caller, ESP, esp.wrapping_add(4));
    1
}

/// `op = 14`: Whole-function replacement for `0x0049da72` (294 bytes, `__thiscall`, `ret 8`).
/// Draws isometric wall vertical color + Z-buffer columns (both clipped and unclipped paths),
/// eliminating `0x49da9e` + `0x49db12` (`~3.31%` of house-panning Guest CPU).
fn iso_wall_cols<H: KernelHost>(caller: &mut H) -> i32 {
    let this_ptr = get_reg(caller, ECX);
    let esp = get_reg(caller, ESP);

    let data = caller.k_mem_mut();
    let mem_len = data.len();

    if !within(esp, 12, mem_len)
        || !within(this_ptr, 0x380, mem_len)
        || !within(0x6f0bbc, 0x1c, mem_len)
    {
        ISO_WALL_FB.fetch_add(1, Ordering::Relaxed);
        return 0;
    }

    let base = data.as_mut_ptr();
    let ret_addr = unsafe { read_u32_le(base, esp) };

    // Early-out if [this + 0x37c] != 0.
    let guard = unsafe { read_u32_le(base, this_ptr.wrapping_add(0x37c)) };
    if guard != 0 {
        ISO_WALL_OK.fetch_add(1, Ordering::Relaxed);
        set_reg(caller, ACTUAL_RETURN, ret_addr);
        set_reg(caller, ESP, esp.wrapping_add(12));
        return 1;
    }

    let list_ptr = unsafe { read_u32_le(base, esp.wrapping_add(4)) };
    let clipped = (unsafe { read_u32_le(base, esp.wrapping_add(8)) } & 0xff) != 0;
    if !within(list_ptr, 0x14, mem_len) {
        ISO_WALL_FB.fetch_add(1, Ordering::Relaxed);
        return 0;
    }

    let z_val = unsafe { read_u16_le(base, this_ptr.wrapping_add(0x18)) as u16 };
    let cur_start = unsafe { read_u32_le(base, list_ptr.wrapping_add(0x0c)) };
    let cur_end = unsafe { read_u32_le(base, list_ptr.wrapping_add(0x10)) };
    if cur_start == cur_end {
        ISO_WALL_OK.fetch_add(1, Ordering::Relaxed);
        set_reg(caller, ACTUAL_RETURN, ret_addr);
        set_reg(caller, ESP, esp.wrapping_add(12));
        return 1;
    }
    if cur_end < cur_start
        || ((cur_end - cur_start) % 0x28) != 0
        || !within(cur_start, cur_end - cur_start, mem_len)
    {
        ISO_WALL_FB.fetch_add(1, Ordering::Relaxed);
        return 0;
    }

    let color_stride = unsafe { read_u32_le(base, 0x6f0bbc) };
    let color_base = unsafe { read_u32_le(base, 0x6f0bcc) };
    let z_base = unsafe { read_u32_le(base, 0x6f0bd0) };
    let z_stride = unsafe { read_u32_le(base, 0x6f0bd4) };
    let clip_top = unsafe { read_u16_le(base, 0x6f0bc0) as i16 as i32 };
    let clip_bottom = unsafe { read_u16_le(base, 0x6f0bc4) as i16 as i32 };
    let clip_width = unsafe { read_u16_le(base, 0x6f0bc6) as i16 as i32 };

    // Pre-validate all column writes before mutating memory so fallback is clean.
    let mut cur = cur_start;
    while cur < cur_end {
        let y_bot = unsafe { read_u32_le(base, cur.wrapping_add(0x18)) as i32 };
        let x = unsafe { read_u32_le(base, cur.wrapping_add(0x1c)) as i32 };
        let h = unsafe { read_u32_le(base, cur.wrapping_add(0x24)) as i32 };
        let (y_start, count) = if clipped {
            let y_top = y_bot.wrapping_sub(h).wrapping_add(1);
            if x < 0 || x >= clip_width || y_bot < clip_top || y_top >= clip_bottom {
                cur += 0x28;
                continue;
            }
            let y0 = y_top.max(clip_top);
            let y1 = y_bot.min(clip_bottom - 1);
            if y1 < y0 {
                cur += 0x28;
                continue;
            }
            (y1, (y1 - y0 + 1) as u32)
        } else {
            if h <= 0 {
                cur += 0x28;
                continue;
            }
            (y_bot, h as u32)
        };
        let c_hi = color_base
            .wrapping_add((y_start as u32).wrapping_mul(color_stride))
            .wrapping_add((x as u32).wrapping_shl(1));
        let z_hi = z_base
            .wrapping_add((y_start as u32).wrapping_mul(z_stride))
            .wrapping_add((x as u32).wrapping_shl(1));
        let c_span = (count - 1).checked_mul(color_stride);
        let z_span = (count - 1).checked_mul(z_stride);
        let (Some(cs), Some(zs)) = (c_span, z_span) else {
            ISO_WALL_FB.fetch_add(1, Ordering::Relaxed);
            return 0;
        };
        if c_hi < cs
            || z_hi < zs
            || !within(c_hi, 2, mem_len)
            || !within(z_hi, 2, mem_len)
        {
            ISO_WALL_FB.fetch_add(1, Ordering::Relaxed);
            return 0;
        }
        cur += 0x28;
    }

    let z_bytes = z_val.to_le_bytes();
    let c_step = color_stride as usize;
    let z_step = z_stride as usize;
    let mut cur = cur_start;
    unsafe {
        while cur < cur_end {
            let y_bot = read_u32_le(base, cur.wrapping_add(0x18)) as i32;
            let x = read_u32_le(base, cur.wrapping_add(0x1c)) as i32;
            let color = (read_u16_le(base, cur.wrapping_add(0x20)) as u16).to_le_bytes();
            let h = read_u32_le(base, cur.wrapping_add(0x24)) as i32;
            let (y_start, mut count) = if clipped {
                let y_top = y_bot.wrapping_sub(h).wrapping_add(1);
                if x < 0 || x >= clip_width || y_bot < clip_top || y_top >= clip_bottom {
                    cur += 0x28;
                    continue;
                }
                let y0 = y_top.max(clip_top);
                let y1 = y_bot.min(clip_bottom - 1);
                if y1 < y0 {
                    cur += 0x28;
                    continue;
                }
                (y1, (y1 - y0 + 1) as u32)
            } else {
                if h <= 0 {
                    cur += 0x28;
                    continue;
                }
                (y_bot, h as u32)
            };
            let mut cp = base.add(
                color_base
                    .wrapping_add((y_start as u32).wrapping_mul(color_stride))
                    .wrapping_add((x as u32).wrapping_shl(1)) as usize,
            );
            let mut zp = base.add(
                z_base
                    .wrapping_add((y_start as u32).wrapping_mul(z_stride))
                    .wrapping_add((x as u32).wrapping_shl(1)) as usize,
            );
            while count > 0 {
                *cp = color[0];
                *cp.add(1) = color[1];
                *zp = z_bytes[0];
                *zp.add(1) = z_bytes[1];
                count -= 1;
                if count > 0 {
                    cp = cp.sub(c_step);
                    zp = zp.sub(z_step);
                }
            }
            cur += 0x28;
        }
    }

    ISO_WALL_OK.fetch_add(1, Ordering::Relaxed);
    set_reg(caller, ACTUAL_RETURN, ret_addr);
    set_reg(caller, ESP, esp.wrapping_add(12));
    1
}

/// `op = 15`: Mid-function block-jump kernel `0x49ef5f -> 0x49efb3` inside `0x0049ee29`.
/// Performs masked Z-tested 8->16bpp isometric floor/wall span drawing, eliminating `0x49ef5f` (`~1.97%`).
fn iso_masked_span<H: KernelHost>(caller: &mut H) -> i32 {
    let ebp = get_reg(caller, EBP);
    let edx_i = get_reg(caller, EDX) as i32;
    let ebx_i = get_reg(caller, EBX) as i32;
    let edi = get_reg(caller, EDI);

    if edx_i < 0 || ebx_i <= edx_i {
        ISO_MASKED_FB.fetch_add(1, Ordering::Relaxed);
        return 0;
    }

    let data = caller.k_mem_mut();
    let mem_len = data.len();

    if ebp < 0x48
        || !within(ebp - 0x48, 0x80, mem_len)
        || !within(0x668440, 256, mem_len)
    {
        ISO_MASKED_FB.fetch_add(1, Ordering::Relaxed);
        return 0;
    }

    let base = data.as_mut_ptr();
    let (mask_row, z_bias, src_row, palette, color_delta) = unsafe {
        (
            read_u32_le(base, ebp.wrapping_add(0x34)),
            read_u32_le(base, ebp.wrapping_add(0x14)) as i32,
            read_u32_le(base, ebp.wrapping_add(0x0c)),
            read_u32_le(base, ebp.wrapping_add(0x1c)),
            read_u32_le(base, ebp.wrapping_sub(0x08)),
        )
    };

    let start_x = edx_i as u32;
    let end_x = ebx_i as u32;
    let span = end_x - start_x;
    let color_start = edi.wrapping_add(color_delta);

    if !within(mask_row.wrapping_add(start_x), span, mem_len)
        || !within(src_row.wrapping_add(start_x), span, mem_len)
        || !within(edi, span.saturating_mul(2), mem_len)
        || !within(color_start, span.saturating_mul(2), mem_len)
        || !within(palette, 512, mem_len)
    {
        ISO_MASKED_FB.fetch_add(1, Ordering::Relaxed);
        return 0;
    }

    // Load the 8 possible Z-table pointers & biases from [ebp-0x48..ebp-0x28] and [ebp-0x28..ebp-0x08].
    let mut z_ptrs = [0u32; 8];
    let mut z_offs = [0i32; 8];
    unsafe {
        for k in 0..8usize {
            z_ptrs[k] = read_u32_le(base, ebp - 0x48 + (k as u32) * 4);
            z_offs[k] = read_u32_le(base, ebp - 0x28 + (k as u32) * 4) as i32;
        }
    }

    // Pre-scan active mask bytes to verify every referenced k < 8 and z_ptrs[k] is in bounds.
    unsafe {
        let lut = base.add(0x668440);
        let mask_p = base.add(mask_row as usize);
        let mut x = start_x;
        while x < end_x {
            let m = *mask_p.add(x as usize);
            if m != 0xff {
                let k = *lut.add(m as usize) as usize;
                if k >= 8 || !within(z_ptrs[k].wrapping_add(x.wrapping_mul(2)), 2, mem_len) {
                    ISO_MASKED_FB.fetch_add(1, Ordering::Relaxed);
                    return 0;
                }
            }
            x += 1;
        }
    }

    unsafe {
        let lut = base.add(0x668440);
        let mask_p = base.add(mask_row as usize);
        let src_p = base.add(src_row as usize);
        let pal_p = base.add(palette as usize);
        let mut z_dst = base.add(edi as usize);
        let mut c_dst = base.add(color_start as usize);
        let mut x = start_x;
        while x < end_x {
            let mp = mask_p.add(x as usize);
            let m = *mp;
            if m != 0xff {
                *mp = 0xff;
                let k = *lut.add(m as usize) as usize;
                let zp = base.add(z_ptrs[k].wrapping_add(x.wrapping_mul(2)) as usize);
                let z_new = i32::from(u16::from_le_bytes([*zp, *zp.add(1)]))
                    .wrapping_add(z_offs[k])
                    .wrapping_add(z_bias);
                let z_cur = i32::from(u16::from_le_bytes([*z_dst, *z_dst.add(1)])).wrapping_add(1);
                if z_new <= z_cur {
                    let zb = (z_new as u16).to_le_bytes();
                    *z_dst = zb[0];
                    *z_dst.add(1) = zb[1];
                    let idx = usize::from(*src_p.add(x as usize));
                    let pp = pal_p.add(idx * 2);
                    *c_dst = *pp;
                    *c_dst.add(1) = *pp.add(1);
                }
            }
            x += 1;
            z_dst = z_dst.add(2);
            c_dst = c_dst.add(2);
        }
    }

    ISO_MASKED_OK.fetch_add(1, Ordering::Relaxed);
    set_reg(caller, EDX, end_x);
    set_reg(caller, EDI, edi.wrapping_add(span.wrapping_mul(2)));
    1
}

#[inline(always)]
unsafe fn cache_gc_should_evict(
    base: *const u8,
    mem_len: usize,
    obj: u32,
    gc_timeout: u32,
    deadline: u32,
) -> bool {
    if obj == 0 {
        return false;
    }
    if !within(obj, 0x7d, mem_len) {
        return true;
    }
    if read_u32_le(base, obj) != 1 {
        return false;
    }
    if *base.add(obj.wrapping_add(0x7c) as usize) != 0 {
        return false;
    }
    let ts = read_u32_le(base, obj.wrapping_add(0x78));
    if ts == 0 {
        return false;
    }
    let diff = read_u32_le(base, obj.wrapping_add(0x70))
        .wrapping_sub(read_u32_le(base, obj.wrapping_add(0x6c)));
    if (diff & 0xffff_fffc) != 0 {
        return false;
    }
    ts.wrapping_add(gc_timeout) < deadline
}

/// `op = 16`: Mid-function block-jump kernel `0x5a0457 -> 0x5a0479` inside `0x005a042b`.
/// Fast-scans the hashtable iterator `[ebp-8]` skipping entries that fail `0x5a38fd`'s
/// three null/zero guards (`[node+0x2c] != 0 && byte[node+0x30] != 0 && [node+0x34] != 0`),
/// eliminating `0x5a0457` + `0x5a38fd` (`~24.25%` of Guest CPU).
fn cache_gc_sweep<H: KernelHost>(caller: &mut H) -> i32 {
    let ebp = get_reg(caller, EBP);
    let deadline = get_reg(caller, ESI);
    let smooth_pan = caller.k_smooth_pan();

    let data = caller.k_mem_mut();
    let mem_len = data.len();

    if ebp < 8 || !within(ebp - 8, 8, mem_len) || !within(0x6d1a4c, 4, mem_len) {
        return 0;
    }

    // Dynamic Pan LOD: defer background LRU cache GC sweep while actively panning under
    // frame-time pressure (`> 50 ms`); sweeps resume immediately once panning stops.
    if let Some(sp) = smooth_pan.as_ref() {
        if sp.is_pan_lod_active() {
            unsafe { write_u32_le(data.as_mut_ptr(), ebp - 8, 0) };
            sp.record_lod_gc_deferred();
            return 1;
        }
    }

    let base = data.as_mut_ptr();
    let gc_timeout = unsafe { read_u32_le(base, 0x6d1a4c) };
    let mut node = unsafe { read_u32_le(base, ebp - 8) };
    if node == 0 {
        GC_SWEEP_OK.fetch_add(1, Ordering::Relaxed);
        return 1;
    }
    let table = unsafe { read_u32_le(base, ebp - 4) };
    if !within(table, 12, mem_len) {
        return 0;
    }
    let (begin, end) = unsafe {
        (
            read_u32_le(base, table.wrapping_add(4)),
            read_u32_le(base, table.wrapping_add(8)),
        )
    };
    if end < begin || ((end - begin) & 3) != 0 {
        return 0;
    }
    let count = (end - begin) >> 2;
    if count == 0 || !within(begin, end - begin, mem_len) {
        return 0;
    }

    let mut bucket_idx: Option<u32> = None;
    let mut visited = 0u32;
    const MAX_VISITED: u32 = 1_000_000;

    while node != 0 {
        if visited >= MAX_VISITED || !within(node, 0x38, mem_len) {
            unsafe { write_u32_le(base, ebp - 8, node) };
            return 0;
        }
        visited += 1;

        // Check `0x5a0460` + `0x5a38fd` + `0x5979d5` read-only eviction predicate (ecx = node + 4):
        //   [node + 0x2c] != 0 && byte[node + 0x30] != 0 && obj = [node + 0x34] != 0
        //   0x5979d5(obj, deadline):
        //     [obj] == 1 && byte[obj+0x7c] == 0 && ts = [obj+0x78] != 0
        //     && (([obj+0x70] - [obj+0x6c]) & 0xffff_fffc) == 0
        //     && ts.wrapping_add([0x6d1a4c]) < deadline (unsigned)
        let needs_call = unsafe {
            let v2c = read_u32_le(base, node.wrapping_add(0x2c));
            if v2c == 0 {
                false
            } else {
                let b30 = *base.add(node.wrapping_add(0x30) as usize);
                if b30 == 0 {
                    false
                } else {
                    let obj = read_u32_le(base, node.wrapping_add(0x34));
                    cache_gc_should_evict(base, mem_len, obj, gc_timeout, deadline)
                }
            }
        };
        if needs_call {
            unsafe { write_u32_le(base, ebp - 8, node) };
            GC_SWEEP_YIELD.fetch_add(1, Ordering::Relaxed);
            return 0;
        }

        // Advance to next node in chain or next non-empty bucket.
        let next = unsafe { read_u32_le(base, node) };
        if next != 0 {
            node = next;
            continue;
        }

        // Chain ended: compute initial bucket index once via 0x5b8dba string hash if needed.
        let mut idx = if let Some(b) = bucket_idx {
            b.wrapping_add(1)
        } else {
            let str_ptr = unsafe { read_u32_le(base, node.wrapping_add(8)) };
            if !within(str_ptr, 1, mem_len) {
                unsafe { write_u32_le(base, ebp - 8, node) };
                return 0;
            }
            let max_scan = (mem_len - (str_ptr as usize)).min(4096);
            let mut hash = 0u32;
            let mut terminated = false;
            unsafe {
                let sp = base.add(str_ptr as usize);
                for i in 0..max_scan {
                    let b = *sp.add(i);
                    if b == 0 {
                        terminated = true;
                        break;
                    }
                    let sx = (b as i8) as i32 as u32;
                    hash = hash.wrapping_add(sx).wrapping_mul(0x401);
                    hash ^= hash >> 6;
                }
            }
            if !terminated {
                unsafe { write_u32_le(base, ebp - 8, node) };
                return 0;
            }
            let t1 = hash.wrapping_mul(9);
            let final_hash = (t1 ^ (t1 >> 11)).wrapping_mul(0x8001);
            (final_hash % count).wrapping_add(1)
        };

        let mut found = 0u32;
        unsafe {
            while idx < count {
                let b = read_u32_le(base, begin.wrapping_add(idx.wrapping_mul(4)));
                if b != 0 {
                    found = b;
                    bucket_idx = Some(idx);
                    break;
                }
                idx += 1;
            }
        }
        node = found;
    }

    unsafe { write_u32_le(base, ebp - 8, 0) };
    GC_SWEEP_OK.fetch_add(1, Ordering::Relaxed);
    1
}

/// `op = 17`: Whole-function replacement for `0x004bbf78` (761 bytes, `cdecl`, `ret`).
/// Single-pass Z-tested 8->16bpp isometric sprite span blitter, eliminating
/// `0x4bbfcc` + `0x4bc03a` + `0x4bc1d9` + `0x4bc241` (`~9.27%` of Guest CPU).
fn iso_sprite_z_blit<H: KernelHost>(caller: &mut H) -> i32 {
    let esp = get_reg(caller, ESP);

    let data = caller.k_mem_mut();
    let mem_len = data.len();

    if !within(esp, 0x24, mem_len) {
        SPR_ZBLIT_FB.fetch_add(1, Ordering::Relaxed);
        return 0;
    }

    let base = data.as_mut_ptr();
    let (ret_addr, count_i, src, dst_color, dst_z, pal, z_bias, z_lut, step_i) = unsafe {
        (
            read_u32_le(base, esp),
            read_u32_le(base, esp.wrapping_add(0x04)) as i32,
            read_u32_le(base, esp.wrapping_add(0x08)),
            read_u32_le(base, esp.wrapping_add(0x0c)),
            read_u32_le(base, esp.wrapping_add(0x10)),
            read_u32_le(base, esp.wrapping_add(0x14)),
            read_u32_le(base, esp.wrapping_add(0x18)) as i32,
            read_u32_le(base, esp.wrapping_add(0x1c)),
            read_u32_le(base, esp.wrapping_add(0x20)) as i32,
        )
    };

    if count_i <= 0 {
        SPR_ZBLIT_OK.fetch_add(1, Ordering::Relaxed);
        set_reg(caller, ACTUAL_RETURN, ret_addr);
        set_reg(caller, ESP, esp.wrapping_add(4));
        return 1;
    }
    if count_i > 160 {
        SPR_ZBLIT_FB.fetch_add(1, Ordering::Relaxed);
        return 0;
    }
    let count = count_i as u32;
    let dst_bytes = count * 2;
    let Some((src_min, src_len)) = plane_bounds(src, step_i, 2, count, mem_len) else {
        SPR_ZBLIT_FB.fetch_add(1, Ordering::Relaxed);
        return 0;
    };

    if !within(dst_color, dst_bytes, mem_len)
        || !within(dst_z, dst_bytes, mem_len)
        || !within(pal, 512, mem_len)
        || !within(z_lut, 512, mem_len)
        || !disjoint(dst_color, dst_bytes, src_min, src_len)
        || !disjoint(dst_z, dst_bytes, src_min, src_len)
        || !disjoint(dst_color, dst_bytes, pal, 512)
        || !disjoint(dst_z, dst_bytes, pal, 512)
        || !disjoint(dst_color, dst_bytes, z_lut, 512)
        || !disjoint(dst_z, dst_bytes, z_lut, 512)
        || !disjoint(dst_color, dst_bytes, dst_z, dst_bytes)
    {
        SPR_ZBLIT_FB.fetch_add(1, Ordering::Relaxed);
        return 0;
    }

    unsafe {
        let mut sp = base.add(src as usize);
        let mut dc = base.add(dst_color as usize);
        let mut dz = base.add(dst_z as usize);
        let pal_p = base.add(pal as usize);
        let zlut_p = base.add(z_lut as usize);
        let step = step_i as isize;
        let mut rem = count;
        while rem > 0 {
            let z_idx = usize::from(*sp);
            let p_idx = usize::from(*sp.add(1));
            let zl = zlut_p.add(z_idx * 2);
            let z_new = i32::from(i16::from_le_bytes([*zl, *zl.add(1)])).wrapping_add(z_bias);
            let z_cur = i32::from(u16::from_le_bytes([*dz, *dz.add(1)]));
            if z_new <= z_cur {
                let zb = (z_new as u16).to_le_bytes();
                *dz = zb[0];
                *dz.add(1) = zb[1];
                let pp = pal_p.add(p_idx * 2);
                *dc = *pp;
                *dc.add(1) = *pp.add(1);
            }
            rem -= 1;
            if rem > 0 {
                sp = sp.offset(step);
                dc = dc.add(2);
                dz = dz.add(2);
            }
        }
    }

    SPR_ZBLIT_OK.fetch_add(1, Ordering::Relaxed);
    set_reg(caller, ACTUAL_RETURN, ret_addr);
    set_reg(caller, ESP, esp.wrapping_add(4));
    1
}

/// `op = 18`: Mid-function block-jump kernel `0x5f8ff7 -> 0x5f904e` inside `0x005f8eaa`.
/// Interleaves decoded MP3 PCM channels (`[esi+0x1060]` / `[esi+0x1064]`) into output
/// buffer `ebx`, eliminating `0x5f8ff7` (`~3.60%` of Guest CPU).
fn mp3_reinterleave<H: KernelHost>(caller: &mut H) -> i32 {
    let esi = get_reg(caller, ESI);
    let ebp = get_reg(caller, EBP);
    let ebx = get_reg(caller, EBX);
    let ecx = get_reg(caller, ECX);
    let eax = get_reg(caller, EAX);

    let data = caller.k_mem_mut();
    let mem_len = data.len();

    if !within(esi, 0x1080, mem_len) || !within(ebp.wrapping_add(0x0c), 4, mem_len) {
        return 0;
    }

    let base = data.as_mut_ptr();
    let (written, limit, channels, right_ptr) = unsafe {
        (
            read_u32_le(base, esi.wrapping_add(0x1058)),
            read_u32_le(base, ebp.wrapping_add(0x0c)),
            read_u16_le(base, esi.wrapping_add(0x107c)) as u16,
            read_u32_le(base, esi.wrapping_add(0x1064)),
        )
    };

    if ecx >= eax || written >= limit {
        MP3_REINT_OK.fetch_add(1, Ordering::Relaxed);
        return 1;
    }
    if channels != 1 && channels != 2 {
        return 0;
    }
    let left_bytes = eax - ecx;
    if (left_bytes & 1) != 0 {
        return 0;
    }
    let avail_src = left_bytes >> 1;
    let avail_dst = limit - written;
    let n = avail_src.min(avail_dst);
    let src_bytes = n * 2;
    let dst_bytes = n * u32::from(channels) * 2;

    if !within(ecx, src_bytes, mem_len)
        || !within(ebx, dst_bytes, mem_len)
        || (channels == 2 && !within(right_ptr, src_bytes, mem_len))
        || !disjoint(ebx, dst_bytes, ecx, src_bytes)
        || (channels == 2 && !disjoint(ebx, dst_bytes, right_ptr, src_bytes))
    {
        return 0;
    }

    unsafe {
        let lp = base.add(ecx as usize);
        let dp = base.add(ebx as usize);
        if channels == 2 {
            let rp = base.add(right_ptr as usize);
            let mut i = 0usize;
            let count = n as usize;
            while i < count {
                let si = i * 2;
                let di = i * 4;
                *dp.add(di) = *lp.add(si);
                *dp.add(di + 1) = *lp.add(si + 1);
                *dp.add(di + 2) = *rp.add(si);
                *dp.add(di + 3) = *rp.add(si + 1);
                i += 1;
            }
            write_u32_le(base, esi.wrapping_add(0x1064), right_ptr.wrapping_add(src_bytes));
        } else {
            std::ptr::copy_nonoverlapping(lp, dp, src_bytes as usize);
        }
        let new_left = ecx.wrapping_add(src_bytes);
        write_u32_le(base, esi.wrapping_add(0x1060), new_left);
        write_u32_le(base, esi.wrapping_add(0x1058), written.wrapping_add(n));
        set_reg(caller, ECX, new_left);
        set_reg(caller, EBX, ebx.wrapping_add(dst_bytes));
    }

    MP3_REINT_OK.fetch_add(1, Ordering::Relaxed);
    1
}

#[inline(always)]
unsafe fn pacode_mat3x3_inner(
    base: *mut u8,
    mem_len: usize,
    ebx: u32,
    eax: u32,
    edx: u32,
    ecx: u32,
    esi: u32,
    src_stride: i32,
    dst_stride: i32,
) -> bool {
    if esi == 0 || !within(edx, 36, mem_len) || !within(ecx, 12, mem_len) {
        return false;
    }

    if plane_bounds(ebx, src_stride, 12, esi, mem_len).is_none() {
        return false;
    }
    let Some((dst_min, dst_len)) = plane_bounds(eax, dst_stride, 12, esi, mem_len) else {
        return false;
    };
    // Only `edx` (matrix) and `ecx` (translation) are hoisted out of the loop and require
    // disjointness from `dst`. `src` and `dst` may safely interleave or overlap because each
    // iteration reads all 3 source floats before writing the 3 destination floats in the exact
    // same sequential order as x86 `0x665540`.
    if !disjoint(dst_min, dst_len, edx, 36) || !disjoint(dst_min, dst_len, ecx, 12) {
        return false;
    }

    #[inline(always)]
    unsafe fn read_f32_le(p: *const u8) -> f64 {
        f64::from(f32::from_le_bytes([*p, *p.add(1), *p.add(2), *p.add(3)]))
    }
    #[inline(always)]
    unsafe fn write_f32_le(p: *mut u8, v: f64) {
        let b = (v as f32).to_le_bytes();
        *p = b[0];
        *p.add(1) = b[1];
        *p.add(2) = b[2];
        *p.add(3) = b[3];
    }

    let mp = base.add(edx as usize);
    let m00 = read_f32_le(mp);
    let m01 = read_f32_le(mp.add(4));
    let m02 = read_f32_le(mp.add(8));
    let m10 = read_f32_le(mp.add(12));
    let m11 = read_f32_le(mp.add(16));
    let m12 = read_f32_le(mp.add(20));
    let m20 = read_f32_le(mp.add(24));
    let m21 = read_f32_le(mp.add(28));
    let m22 = read_f32_le(mp.add(32));

    let bp = base.add(ecx as usize);
    let bx = read_f32_le(bp);
    let by = read_f32_le(bp.add(4));
    let bz = read_f32_le(bp.add(8));

    let mut sp = base.add(ebx as usize);
    let mut dp = base.add(eax as usize);
    let ss = src_stride as isize;
    let ds = dst_stride as isize;
    let mut rem = esi;
    while rem > 0 {
        let x = read_f32_le(sp);
        let y = read_f32_le(sp.add(4));
        let z = read_f32_le(sp.add(8));
        let ox = x * m00 + y * m10 + z * m20 + bx;
        let oy = x * m01 + y * m11 + z * m21 + by;
        let oz = x * m02 + y * m12 + z * m22 + bz;
        write_f32_le(dp, ox);
        write_f32_le(dp.add(4), oy);
        write_f32_le(dp.add(8), oz);
        rem -= 1;
        if rem > 0 {
            sp = sp.offset(ss);
            dp = dp.offset(ds);
        }
    }
    true
}

/// `op = 19`: Mid-function block-jump kernel `0x665540 -> 0x6655a9` inside `0x00665290` / `0x006652d8` (`PACODE`).
/// Transforms `esi` 3D vertices by 3x3 matrix `edx` + translation `ecx` in native f64->f32 math,
/// eliminating `0x665540` (`~4.66%` of Guest CPU).
fn pacode_mat3x3<H: KernelHost>(caller: &mut H) -> i32 {
    let ebx = get_reg(caller, EBX);
    let eax = get_reg(caller, EAX);
    let edx = get_reg(caller, EDX);
    let ecx = get_reg(caller, ECX);
    let esi = get_reg(caller, ESI);

    if esi == 0 {
        PACODE_MAT_FB.fetch_add(1, Ordering::Relaxed);
        return 0;
    }

    let data = caller.k_mem_mut();
    let mem_len = data.len();

    if !within(0x6d200c, 8, mem_len) {
        PACODE_MAT_FB.fetch_add(1, Ordering::Relaxed);
        return 0;
    }

    let base = data.as_mut_ptr();
    let (src_stride, dst_stride) = unsafe {
        (
            read_u32_le(base, 0x6d200c) as i32,
            read_u32_le(base, 0x6d2010) as i32,
        )
    };

    if !unsafe { pacode_mat3x3_inner(base, mem_len, ebx, eax, edx, ecx, esi, src_stride, dst_stride) } {
        PACODE_MAT_FB.fetch_add(1, Ordering::Relaxed);
        return 0;
    }

    let new_ebx = ebx.wrapping_add(esi.wrapping_mul(src_stride as u32));
    let last_edi = eax.wrapping_add((esi - 1).wrapping_mul(dst_stride as u32));
    let new_eax = eax.wrapping_add(esi.wrapping_mul(dst_stride as u32));
    set_reg(caller, EBX, new_ebx);
    set_reg(caller, EDI, last_edi);
    set_reg(caller, EAX, new_eax);
    set_reg(caller, ESI, 0);

    PACODE_MAT_OK.fetch_add(1, Ordering::Relaxed);
    1
}

/// Core inner implementation for `op = 20` (`0x4c4bbf -> 0x4c4bf6` inside `0x4c4aee`).
/// Masked Z-buffered RGB565 span with ARM64 NEON 16-pixel `0xff` mask fast-skip.
#[inline]
unsafe fn iso_z_mask_span_inner(
    base: *mut u8,
    mem_len: usize,
    mask_base: u32,
    dst_z_base: u32,
    src_z_base: u32,
    dst_c_base: u32,
    src_c_base: u32,
    count: u32,
    z_bias: i32,
) -> bool {
    if count == 0 || count > 4096 {
        return false;
    }
    let bytes2 = count.saturating_mul(2);
    if !within(mask_base, count, mem_len)
        || !within(dst_z_base, bytes2, mem_len)
        || !within(src_z_base, bytes2, mem_len)
        || !within(dst_c_base, bytes2, mem_len)
        || !within(src_c_base, bytes2, mem_len)
    {
        return false;
    }
    if !disjoint(mask_base, count, dst_z_base, bytes2)
        || !disjoint(mask_base, count, src_z_base, bytes2)
        || !disjoint(mask_base, count, dst_c_base, bytes2)
        || !disjoint(mask_base, count, src_c_base, bytes2)
        || !disjoint(dst_z_base, bytes2, src_z_base, bytes2)
        || !disjoint(dst_z_base, bytes2, dst_c_base, bytes2)
        || !disjoint(dst_z_base, bytes2, src_c_base, bytes2)
        || !disjoint(dst_c_base, bytes2, src_z_base, bytes2)
        || !disjoint(dst_c_base, bytes2, src_c_base, bytes2)
    {
        return false;
    }

    let mask_ptr = base.add(mask_base as usize);
    let mut i = 0u32;

    #[cfg(target_arch = "aarch64")]
    {
        use std::arch::aarch64::{vld1q_u8, vminvq_u8};
        while i + 16 <= count {
            let mv = vld1q_u8(mask_ptr.add(i as usize));
            if vminvq_u8(mv) == 0xff {
                i += 16;
                continue;
            }
            let end = i + 16;
            while i < end {
                let mp = mask_ptr.add(i as usize);
                if *mp != 0xff {
                    *mp = 0xff;
                    let off2 = i * 2;
                    let sz = read_u16_le(base, src_z_base + off2) as i32;
                    let dz = read_u16_le(base, dst_z_base + off2) as i32;
                    let z_test = sz.wrapping_add(z_bias);
                    if z_test <= dz + 1 {
                        write_u16_le(base, dst_z_base + off2, z_test as u32);
                        let px = read_u16_le(base, src_c_base + off2);
                        write_u16_le(base, dst_c_base + off2, px);
                    }
                }
                i += 1;
            }
        }
    }

    while i < count {
        let mp = mask_ptr.add(i as usize);
        if *mp != 0xff {
            *mp = 0xff;
            let off2 = i * 2;
            let sz = read_u16_le(base, src_z_base + off2) as i32;
            let dz = read_u16_le(base, dst_z_base + off2) as i32;
            let z_test = sz.wrapping_add(z_bias);
            if z_test <= dz + 1 {
                write_u16_le(base, dst_z_base + off2, z_test as u32);
                let px = read_u16_le(base, src_c_base + off2);
                write_u16_le(base, dst_c_base + off2, px);
            }
        }
        i += 1;
    }
    true
}

/// `op = 20`: Mid-function block-jump kernel `0x4c4bbf -> 0x4c4bf6` inside `0x4c4aee`.
fn iso_z_mask_span<H: KernelHost>(caller: &mut H) -> i32 {
    let ebp = get_reg(caller, EBP);
    let edx = get_reg(caller, EDX);
    let ebx = get_reg(caller, EBX);
    let ecx = get_reg(caller, ECX);

    let x = edx as i32;
    let x_end = ebx as i32;
    if x >= x_end {
        ZMASK_FB.fetch_add(1, Ordering::Relaxed);
        return 0;
    }
    let count = x_end.wrapping_sub(x) as u32;

    let data = caller.k_mem_mut();
    let mem_len = data.len();
    if ebp < 0x10 || !within(ebp - 0x10, 0x48, mem_len) {
        ZMASK_FB.fetch_add(1, Ordering::Relaxed);
        return 0;
    }

    let base = data.as_mut_ptr();
    let (mask_row, src_z_delta, dst_c_delta, src_c_row, z_bias) = unsafe {
        (
            read_u32_le(base, ebp + 0x30),
            read_u32_le(base, ebp - 0x04),
            read_u32_le(base, ebp - 0x10),
            read_u32_le(base, ebp - 0x0c),
            read_u32_le(base, ebp - 0x08) as i32,
        )
    };

    let mask_base = mask_row.wrapping_add(edx);
    let dst_z_base = ecx;
    let src_z_base = ecx.wrapping_add(src_z_delta);
    let dst_c_base = ecx.wrapping_add(dst_c_delta);
    let src_c_base = src_c_row.wrapping_add(edx.wrapping_shl(1));

    if !unsafe {
        iso_z_mask_span_inner(
            base,
            mem_len,
            mask_base,
            dst_z_base,
            src_z_base,
            dst_c_base,
            src_c_base,
            count,
            z_bias,
        )
    } {
        ZMASK_FB.fetch_add(1, Ordering::Relaxed);
        return 0;
    }

    set_reg(caller, EDX, ebx);
    set_reg(caller, ECX, dst_z_base.wrapping_add(count * 2));
    ZMASK_OK.fetch_add(1, Ordering::Relaxed);
    1
}

/// Core inner implementation for `op = 21` (`0x4b14de -> 0x4b1555` inside `0x4b12d3`).
/// Isometric RGB565 shadow darkening with inlined `0x438f9b` + `0x438f12` LUTs and NEON skip.
#[inline]
unsafe fn iso_shadow_span_inner(
    base: *mut u8,
    mem_len: usize,
    shadow_base: u32,
    dst_c_base: u32,
    dst_z_base: u32,
    start_x: i32,
    width: i32,
    clip_left: i32,
    clip_right: i32,
    shade_bias: i32,
    z_threshold: i32,
    lut_base: u32,
    g_shift: u8,
) -> bool {
    if width <= 0 || width > 4096 {
        SHADOW_FB_MASK.fetch_or(1 << 2, Ordering::Relaxed);
        return false;
    }
    let shift = g_shift & 31;
    if shift < 2 || !within(lut_base, 0x12a0, mem_len) {
        SHADOW_FB_MASK.fetch_or(1 << 3, Ordering::Relaxed);
        return false;
    }
    let vis_start_x = start_x.max(clip_left);
    let vis_end_x = start_x.saturating_add(width).min(clip_right);
    if vis_start_x >= vis_end_x {
        return true;
    }
    let i_start = (vis_start_x - start_x) as u32;
    let i_end = (vis_end_x - start_x) as u32;
    let span_len = i_end - i_start;

    let sh_addr = shadow_base.wrapping_add(i_start);
    let dc_addr = dst_c_base.wrapping_add(i_start * 2);
    let dz_addr = dst_z_base.wrapping_add(i_start * 2);
    let bytes2 = span_len * 2;
    if !within(sh_addr, span_len, mem_len) {
        SHADOW_FB_MASK.fetch_or(1 << 4, Ordering::Relaxed);
        return false;
    }
    if !within(dc_addr, bytes2, mem_len) {
        SHADOW_FB_MASK.fetch_or(1 << 5, Ordering::Relaxed);
        return false;
    }
    if !within(dz_addr, bytes2, mem_len) {
        SHADOW_FB_MASK.fetch_or(1 << 6, Ordering::Relaxed);
        return false;
    }
    if !disjoint(dc_addr, bytes2, sh_addr, span_len) {
        SHADOW_FB_MASK.fetch_or(1 << 7, Ordering::Relaxed);
        return false;
    }
    if !disjoint(dc_addr, bytes2, dz_addr, bytes2) {
        SHADOW_FB_MASK.fetch_or(1 << 8, Ordering::Relaxed);
        return false;
    }
    if !disjoint(dc_addr, bytes2, lut_base, 0x12a0) {
        SHADOW_FB_MASK.fetch_or(1 << 9, Ordering::Relaxed);
        return false;
    }

    // LUT offsets relative to lut_base (0x6edef8):
    //   B table: +0x0000 (32*32)
    //   G table: +0x0400 (32*64)
    //   R table: +0x0c00 (32*32)
    //   B out:   +0x1000 (u8[256])
    //   G out:   +0x1020 (u16[256])
    //   R out:   +0x10a0 (u16[256])
    let b_tbl = base.add(lut_base as usize);
    let g_tbl = base.add(lut_base as usize + 0x0400);
    let r_tbl = base.add(lut_base as usize + 0x0c00);
    let b_out_tbl = base.add(lut_base as usize + 0x1000);
    let g_out_off = lut_base + 0x1020;
    let r_out_off = lut_base + 0x10a0;

    let sh_ptr = base.add(sh_addr as usize);
    let mut k = 0u32;

    #[cfg(target_arch = "aarch64")]
    {
        use std::arch::aarch64::{vld1q_u8, vminvq_u8};
        if shade_bias >= 0 && shade_bias <= 0xf8 {
            let skip_thresh = (0xf8 - shade_bias) as u8;
            while k + 16 <= span_len {
                let sv = vld1q_u8(sh_ptr.add(k as usize));
                if vminvq_u8(sv) >= skip_thresh {
                    k += 16;
                    continue;
                }
                let end = k + 16;
                while k < end {
                    let alpha = *sh_ptr.add(k as usize) as i32;
                    let mut shade = alpha.wrapping_add(shade_bias);
                    if shade < 0xf8 {
                        if shade < 0 {
                            shade = 0;
                        }
                        let off2 = k * 2;
                        let dz = read_u16_le(base, dz_addr + off2) as i32;
                        if dz >= z_threshold {
                            let px = read_u16_le(base, dc_addr + off2);
                            let rgb24 = ((((px & 0xf800) << 3) | (px & 0x07e0)) << 2 | (px & 0x1f)) << 3;
                            let s = ((shade as u8) >> 3) as usize;
                            let g_idx = (((rgb24 >> 8) & 0xff) >> shift) as usize;
                            let r_idx = ((rgb24 >> 19) & 0x1f) as usize;
                            let b_idx = ((rgb24 >> 3) & 0x1f) as usize;
                            let gl = *g_tbl.add((s << 6) + g_idx) as u32;
                            let rl = *r_tbl.add((s << 5) + r_idx) as u32;
                            let bl = *b_tbl.add((s << 5) + b_idx) as usize;
                            let out_px = read_u16_le(base, g_out_off + gl * 2)
                                | read_u16_le(base, r_out_off + rl * 2)
                                | u32::from(*b_out_tbl.add(bl));
                            write_u16_le(base, dc_addr + off2, out_px);
                        }
                    }
                    k += 1;
                }
            }
        }
    }

    while k < span_len {
        let alpha = *sh_ptr.add(k as usize) as i32;
        let mut shade = alpha.wrapping_add(shade_bias);
        if shade < 0xf8 {
            if shade < 0 {
                shade = 0;
            }
            let off2 = k * 2;
            let dz = read_u16_le(base, dz_addr + off2) as i32;
            if dz >= z_threshold {
                let px = read_u16_le(base, dc_addr + off2);
                let rgb24 = ((((px & 0xf800) << 3) | (px & 0x07e0)) << 2 | (px & 0x1f)) << 3;
                let s = ((shade as u8) >> 3) as usize;
                let g_idx = (((rgb24 >> 8) & 0xff) >> shift) as usize;
                let r_idx = ((rgb24 >> 19) & 0x1f) as usize;
                let b_idx = ((rgb24 >> 3) & 0x1f) as usize;
                let gl = *g_tbl.add((s << 6) + g_idx) as u32;
                let rl = *r_tbl.add((s << 5) + r_idx) as u32;
                let bl = *b_tbl.add((s << 5) + b_idx) as usize;
                let out_px = read_u16_le(base, g_out_off + gl * 2)
                    | read_u16_le(base, r_out_off + rl * 2)
                    | u32::from(*b_out_tbl.add(bl));
                write_u16_le(base, dc_addr + off2, out_px);
            }
        }
        k += 1;
    }
    true
}

/// `op = 21`: Mid-function block-jump kernel `0x4b14c7 -> 0x4b1555` inside `0x4b12d3`.
/// Hooked at the pre-loop setup block (once per row, right after `width <= 0` guard) so
/// `EDI` = `shadow_base`, `EBX` = `dst_c_base`, `[ebp-0x04]` = `dst_z_base`, `[ebp+0x08]` = `start_x`.
fn iso_shadow_span<H: KernelHost>(caller: &mut H) -> i32 {
    let ebp = get_reg(caller, EBP);
    let ebx = get_reg(caller, EBX);
    let edi = get_reg(caller, EDI);
    let smooth_pan = caller.k_smooth_pan();

    let data = caller.k_mem_mut();
    let mem_len = data.len();

    // Dynamic Pan LOD: skip transient ground shadow darkening spans strictly during >50 ms
    // Lot pan spikes (does not touch walls/floors/objects or Z-buffer); `HouseViewer` triggers
    // a clean full redraw immediately on pan stop so shadows return 100% cleanly.
    if let Some(sp) = smooth_pan.as_ref() {
        if sp.is_pan_lod_active() && ebp >= 0x24 && within(ebp - 0x1c, 4, mem_len) {
            let color_stride_px = unsafe { read_u32_le(data.as_ptr(), ebp - 0x1c) };
            set_reg(caller, EAX, color_stride_px);
            sp.record_lod_shadow_skipped();
            return 1;
        }
    }
    if ebp < 0x24
        || !within(ebp - 0x24, 0x40, mem_len)
        || !within(0x6f0bc2, 6, mem_len)
        || !within(0x6c66ec, 1, mem_len)
    {
        SHADOW_FB_MASK.fetch_or(1 << 0, Ordering::Relaxed);
        SHADOW_FB.fetch_add(1, Ordering::Relaxed);
        return 0;
    }

    let base = data.as_mut_ptr();
    let (
        start_x,
        width,
        dst_z_base,
        shade_bias,
        z_threshold,
        color_stride_px,
        clip_left,
        clip_right,
        g_shift,
    ) = unsafe {
        (
            read_u32_le(base, ebp + 0x08) as i32,
            read_u32_le(base, ebp + 0x18) as i32,
            read_u32_le(base, ebp - 0x04),
            read_u32_le(base, ebp + 0x14) as i32,
            read_u32_le(base, ebp - 0x24) as i32,
            read_u32_le(base, ebp - 0x1c),
            read_u16_le(base, 0x6f0bc2) as i16 as i32,
            read_u16_le(base, 0x6f0bc6) as i16 as i32,
            *base.add(0x6c66ec),
        )
    };

    if !unsafe {
        iso_shadow_span_inner(
            base,
            mem_len,
            edi,
            ebx,
            dst_z_base,
            start_x,
            width,
            clip_left,
            clip_right,
            shade_bias,
            z_threshold,
            0x6edef8,
            g_shift,
        )
    } {
        SHADOW_FB.fetch_add(1, Ordering::Relaxed);
        return 0;
    }

    // `0x4b155e` uses EAX = [ebp-0x1c] (color_stride_px).
    set_reg(caller, EAX, color_stride_px);
    SHADOW_OK.fetch_add(1, Ordering::Relaxed);
    1
}

/// Single bit-exact mono EA XA ADPCM 2-sample decode step matching `0x5fc013..0x5fc165`.
/// Returns `Some((s0, s1))` if decoded from buffered bytes, or `None` if refill (`0x5fc3af`) or guard needed.
#[inline]
unsafe fn ea_xa_step_mono_inner(
    base: *mut u8,
    mem_len: usize,
    this: u32,
    coef_table_base: u32,
    magic_addr: u32,
) -> Option<(u16, u16)> {
    if !within(this, 0xf70, mem_len)
        || !within(coef_table_base, 0x420, mem_len)
        || !within(magic_addr, 8, mem_len)
    {
        return None;
    }

    let mut pos = read_u32_le(base, this + 0xf04) as i32;
    let mut rem_pairs = read_u32_le(base, this + 0xf08);
    if pos < 0 || pos >= 0xf00 {
        return None; // Needs refill via 0x5fc3af
    }

    let c1: f32;
    let c2: f32;
    let shift: u32;
    if rem_pairs == 0 {
        if pos + 1 >= 0xf00 {
            return None; // Misaligned header at buffer end; let Wasm handle
        }
        let hdr = *base.add((this + 4 + pos as u32) as usize);
        let coef_idx = u32::from(hdr >> 4);
        if coef_idx >= 4 {
            return None;
        }
        c1 = f32::from_bits(read_u32_le(base, coef_table_base + coef_idx * 4));
        c2 = f32::from_bits(read_u32_le(base, coef_table_base + 0x10 + coef_idx * 4));
        write_u32_le(base, this + 0xf10, c1.to_bits());
        write_u32_le(base, this + 0xf14, c2.to_bits());
        rem_pairs = 0x0e;
        shift = u32::from(hdr & 0x0f);
        write_u32_le(base, this + 0xf40, shift);
        pos += 1;
    } else {
        c1 = f32::from_bits(read_u32_le(base, this + 0xf10));
        c2 = f32::from_bits(read_u32_le(base, this + 0xf14));
        shift = read_u32_le(base, this + 0xf40);
        if shift >= 16 {
            return None;
        }
    }

    let byte = *base.add((this + 4 + pos as u32) as usize);
    let nib0 = u32::from(byte >> 4);
    let nib1 = u32::from(byte & 0x0f);
    write_u32_le(base, this + 0xf30, nib0);
    write_u32_le(base, this + 0xf34, nib1);

    let prev0 = read_u32_le(base, this + 0xf20) as i32 as f64;
    let prev1 = read_u32_le(base, this + 0xf24) as i32 as f64;
    let magic_lo = read_u32_le(base, magic_addr);
    let magic_hi = read_u32_le(base, magic_addr + 4);
    let magic = f64::from_bits(u64::from(magic_lo) | (u64::from(magic_hi) << 32));

    let delta0 = f32::from_bits(read_u32_le(
        base,
        coef_table_base + 0x20 + ((shift << 4) + nib0) * 4,
    )) as f64;
    let delta1 = f32::from_bits(read_u32_le(
        base,
        coef_table_base + 0x20 + ((shift << 4) + nib1) * 4,
    )) as f64;

    let c1d = c1 as f64;
    let c2d = c2 as f64;

    let s0_f = (prev1 * c2d + delta0) + (prev0 * c1d);
    let s0_i32 = (((s0_f + magic).to_bits() as u32).wrapping_add(0x8000_0000)) as i32;
    write_u32_le(base, this + 0xf24, s0_i32 as u32);

    let s1_f = ((s0_i32 as f64) * c1d + delta1) + (prev0 * c2d);
    let s1_i32 = (((s1_f + magic).to_bits() as u32).wrapping_add(0x8000_0000)) as i32;
    write_u32_le(base, this + 0xf20, s1_i32 as u32);

    write_u32_le(base, this + 0xf04, (pos + 1) as u32);
    write_u32_le(base, this + 0xf08, rem_pairs.wrapping_sub(1));

    Some((s0_i32 as u16, s1_i32 as u16))
}

/// `op = 22`: Mid-function block-jump kernel `0x5fbf78 -> 0x5fbf8e` inside `0x5fbf2e`.
/// Decodes mono EA XA ADPCM pairs in native Rust; yields back to `0x5fbf78` only on refill (`0x5fc3af`).
fn ea_xa_decode_mono<H: KernelHost>(caller: &mut H) -> i32 {
    let ebp = get_reg(caller, EBP);
    let mut ebx = get_reg(caller, EBX);
    let mut edi = get_reg(caller, EDI);
    if edi == 0 || edi > 65536 {
        return 0;
    }

    let data = caller.k_mem_mut();
    let mem_len = data.len();
    if ebp < 4 || !within(ebp - 4, 16, mem_len) {
        return 0;
    }

    let base = data.as_mut_ptr();
    let (this, mut out_ptr) = unsafe { (read_u32_le(base, ebp - 4), read_u32_le(base, ebp + 8)) };
    if ebx != out_ptr.wrapping_add(2) {
        return 0;
    }
    let out_bytes = edi.saturating_mul(4);
    if !within(out_ptr, out_bytes, mem_len)
        || !within(this, 0xf70, mem_len)
        || !disjoint(out_ptr, out_bytes, this, 0xf70)
    {
        return 0;
    }

    let mut done_any = false;
    while edi > 0 {
        let Some((s0, s1)) = (unsafe { ea_xa_step_mono_inner(base, mem_len, this, 0x6d7c8c, 0x673d40) }) else {
            // Hit refill boundary (pos >= 0xf00) or guard; commit progress and yield 1 step to Wasm.
            if done_any {
                unsafe { write_u32_le(base, ebp + 8, out_ptr) };
                set_reg(caller, EBX, ebx);
                set_reg(caller, EDI, edi);
                EAXA_OK.fetch_add(1, Ordering::Relaxed);
            }
            EAXA_REFILL.fetch_add(1, Ordering::Relaxed);
            return 0;
        };
        unsafe {
            write_u16_le(base, out_ptr, u32::from(s0));
            write_u16_le(base, out_ptr + 2, u32::from(s1));
        }
        out_ptr = out_ptr.wrapping_add(4);
        ebx = ebx.wrapping_add(4);
        edi -= 1;
        done_any = true;
    }

    unsafe { write_u32_le(base, ebp + 8, out_ptr) };
    set_reg(caller, EBX, ebx);
    set_reg(caller, EDI, 0);
    EAXA_OK.fetch_add(1, Ordering::Relaxed);
    1
}

/// `op = 23`: Whole-function native kernel for `0x5fc013` (single mono EA XA 2-sample decode).
/// Falls back cleanly to Wasm when buffer refill (`0x5fc3af`) is required.
fn ea_xa_step_mono_whole<H: KernelHost>(caller: &mut H) -> i32 {
    let this = get_reg(caller, ECX);
    let esp = get_reg(caller, ESP);

    let data = caller.k_mem_mut();
    let mem_len = data.len();
    if !within(esp, 12, mem_len) {
        return 0;
    }
    let base = data.as_mut_ptr();
    let (ret_addr, out0, out1) = unsafe {
        (
            read_u32_le(base, esp),
            read_u32_le(base, esp + 4),
            read_u32_le(base, esp + 8),
        )
    };
    if !within(out0, 2, mem_len)
        || !within(out1, 2, mem_len)
        || !disjoint(out0, 2, this, 0xf70)
        || !disjoint(out1, 2, this, 0xf70)
    {
        return 0;
    }

    let Some((s0, s1)) = (unsafe { ea_xa_step_mono_inner(base, mem_len, this, 0x6d7c8c, 0x673d40) }) else {
        EAXA_REFILL.fetch_add(1, Ordering::Relaxed);
        return 0;
    };

    unsafe {
        write_u16_le(base, out0, u32::from(s0));
        write_u16_le(base, out1, u32::from(s1));
    }
    let eax = get_reg(caller, EAX);
    set_reg(caller, EAX, (eax & 0xffff_ff00) | 1);
    set_reg(caller, ACTUAL_RETURN, ret_addr);
    set_reg(caller, ESP, esp.wrapping_add(12));
    EAXA_OK.fetch_add(1, Ordering::Relaxed);
    1
}

/// Core inner implementation for `op = 24` (`0x5c74c0`, whole-function 3D vertex AABB expansion).
/// Returns `Some(changed)` on success, or `None` on invalid bounds / NaN (fallback to Wasm).
#[inline]
unsafe fn vertex_aabb_inner(
    base: *mut u8,
    mem_len: usize,
    aabb_ptr: u32,
    verts_ptr: u32,
    count: i32,
) -> Option<bool> {
    if count < 0 || count > 65536 {
        return None;
    }
    let vbytes = (count as u32).saturating_mul(12);
    if !within(aabb_ptr, 24, mem_len) || !within(verts_ptr, vbytes, mem_len) {
        return None;
    }
    if count > 0 && !disjoint(aabb_ptr, 24, verts_ptr, vbytes) {
        return None;
    }

    let old_min = [
        f32::from_bits(read_u32_le(base, aabb_ptr)),
        f32::from_bits(read_u32_le(base, aabb_ptr + 4)),
        f32::from_bits(read_u32_le(base, aabb_ptr + 8)),
    ];
    let old_max = [
        f32::from_bits(read_u32_le(base, aabb_ptr + 12)),
        f32::from_bits(read_u32_le(base, aabb_ptr + 16)),
        f32::from_bits(read_u32_le(base, aabb_ptr + 20)),
    ];
    if old_min.iter().any(|v| v.is_nan()) || old_max.iter().any(|v| v.is_nan()) {
        return None;
    }

    let mut min_x = old_min[0];
    let mut min_y = old_min[1];
    let mut min_z = old_min[2];
    let mut max_x = old_max[0];
    let mut max_y = old_max[1];
    let mut max_z = old_max[2];

    let n = count as usize;
    let mut i = 0usize;

    #[cfg(target_arch = "aarch64")]
    {
        use std::arch::aarch64::{
            vdupq_n_f32, vld3q_f32, vmaxq_f32, vmaxvq_f32, vminq_f32, vminvq_f32,
        };
        if n >= 4 && (verts_ptr & 3) == 0 && ((base as usize) & 3) == 0 {
            let mut v_min_x = vdupq_n_f32(min_x);
            let mut v_min_y = vdupq_n_f32(min_y);
            let mut v_min_z = vdupq_n_f32(min_z);
            let mut v_max_x = vdupq_n_f32(max_x);
            let mut v_max_y = vdupq_n_f32(max_y);
            let mut v_max_z = vdupq_n_f32(max_z);
            let vp = base.add(verts_ptr as usize) as *const f32;
            while i + 4 <= n {
                let xyz = vld3q_f32(vp.add(i * 3));
                v_min_x = vminq_f32(v_min_x, xyz.0);
                v_min_y = vminq_f32(v_min_y, xyz.1);
                v_min_z = vminq_f32(v_min_z, xyz.2);
                v_max_x = vmaxq_f32(v_max_x, xyz.0);
                v_max_y = vmaxq_f32(v_max_y, xyz.1);
                v_max_z = vmaxq_f32(v_max_z, xyz.2);
                i += 4;
            }
            min_x = vminvq_f32(v_min_x);
            min_y = vminvq_f32(v_min_y);
            min_z = vminvq_f32(v_min_z);
            max_x = vmaxvq_f32(v_max_x);
            max_y = vmaxvq_f32(v_max_y);
            max_z = vmaxvq_f32(v_max_z);
            if min_x.is_nan()
                || min_y.is_nan()
                || min_z.is_nan()
                || max_x.is_nan()
                || max_y.is_nan()
                || max_z.is_nan()
            {
                return None;
            }
        }
    }

    while i < n {
        let va = verts_ptr + (i as u32) * 12;
        let x = f32::from_bits(read_u32_le(base, va));
        let y = f32::from_bits(read_u32_le(base, va + 4));
        let z = f32::from_bits(read_u32_le(base, va + 8));
        if x.is_nan() || y.is_nan() || z.is_nan() {
            return None;
        }
        if x < min_x {
            min_x = x;
        }
        if x > max_x {
            max_x = x;
        }
        if y < min_y {
            min_y = y;
        }
        if y > max_y {
            max_y = y;
        }
        if z < min_z {
            min_z = z;
        }
        if z > max_z {
            max_z = z;
        }
        i += 1;
    }

    write_u32_le(base, aabb_ptr, min_x.to_bits());
    write_u32_le(base, aabb_ptr + 4, min_y.to_bits());
    write_u32_le(base, aabb_ptr + 8, min_z.to_bits());
    write_u32_le(base, aabb_ptr + 12, max_x.to_bits());
    write_u32_le(base, aabb_ptr + 16, max_y.to_bits());
    write_u32_le(base, aabb_ptr + 20, max_z.to_bits());

    let changed = min_x < old_min[0]
        || min_y < old_min[1]
        || min_z < old_min[2]
        || max_x > old_max[0]
        || max_y > old_max[1]
        || max_z > old_max[2];
    Some(changed)
}

/// `op = 24`: Whole-function native kernel for `0x5c74c0` (3D vertex AABB expansion).
fn vertex_aabb<H: KernelHost>(caller: &mut H) -> i32 {
    let aabb_ptr = get_reg(caller, ECX);
    let verts_ptr = get_reg(caller, EDX);
    let esp = get_reg(caller, ESP);

    let data = caller.k_mem_mut();
    let mem_len = data.len();
    if !within(esp, 12, mem_len) {
        AABB_FB.fetch_add(1, Ordering::Relaxed);
        return 0;
    }

    let base = data.as_mut_ptr();
    let (ret_addr, count) = unsafe { (read_u32_le(base, esp), read_u32_le(base, esp + 4) as i32) };

    let Some(changed) = (unsafe { vertex_aabb_inner(base, mem_len, aabb_ptr, verts_ptr, count) }) else {
        AABB_FB.fetch_add(1, Ordering::Relaxed);
        return 0;
    };

    let eax = get_reg(caller, EAX);
    set_reg(caller, EAX, (eax & 0xffff_ff00) | (changed as u32));
    set_reg(caller, ACTUAL_RETURN, ret_addr);
    set_reg(caller, ESP, esp.wrapping_add(12));
    AABB_OK.fetch_add(1, Ordering::Relaxed);
    1
}

/// Core inner implementation for `op = 25` (`0x49d957 -> 0x49d9e7` inside `0x49d914`).
/// Returns `Ok(())` on full completion, or `Err(cur_esi)` if a guard fails mid-span.
#[inline]
unsafe fn iso_uv_span_inner(
    base: *mut u8,
    mem_len: usize,
    mut esi: u32,
    end: u32,
    edi: u32,
    arg_c: u32,
    arg_10: u32,
    scale_i32: i32,
    u_params: u32,
    v_params: u32,
) -> Result<(), u32> {
    if esi >= end || (end - esi) % 40 != 0 {
        return Err(esi);
    }
    let span_bytes = end - esi;
    if !within(esi, span_bytes, mem_len)
        || !within(edi, 0x37c, mem_len)
        || !within(u_params, 8, mem_len)
        || !within(v_params, 8, mem_len)
        || !disjoint(esi, span_bytes, edi, 0x37c)
        || !disjoint(esi, span_bytes, u_params, 8)
        || !disjoint(esi, span_bytes, v_params, 8)
    {
        return Err(esi);
    }
    let u_max = read_u32_le(base, edi + 0x4c) as i32;
    let v_max = read_u32_le(base, edi + 0x7c) as i32;
    if u_max <= 0 || v_max <= 0 {
        return Err(esi);
    }
    let row_ptrs = read_u32_le(base, edi + 0x70);
    let row_ptrs_bytes = (v_max as u32).saturating_mul(4);
    if !within(row_ptrs, row_ptrs_bytes, mem_len) || !disjoint(esi, span_bytes, row_ptrs, row_ptrs_bytes) {
        return Err(esi);
    }
    let dec_flag = *base.add((edi + 0x378) as usize) != 0;
    let u_base = read_u32_le(base, u_params) as i32;
    let u_step = read_u32_le(base, u_params + 4) as i32;
    let v_base = read_u32_le(base, v_params) as i32;
    let v_step = read_u32_le(base, v_params + 4) as i32;
    let scale_f64 = scale_i32 as f64;

    while esi < end {
        let f_val = f32::from_bits(read_u32_le(base, esi + 0x10)) as f64;
        let prod = scale_f64 * f_val;
        if !(prod >= -9223372036854775808.0 && prod < 9223372036854775808.0) {
            return Err(esi);
        }
        let trunc = (prod as i64) as i32;
        let y = (trunc as u32).wrapping_add(arg_10);
        let dy = y.wrapping_sub(arg_10) as i32;

        let mut u = ((u_step.wrapping_mul(dy).wrapping_add(u_base)) >> 8)
            .wrapping_add(read_u32_le(base, esi + 0x14) as i32);
        if u < 0 {
            u = 0;
        }
        if u >= u_max {
            u = u_max - 1;
        }

        let mut v = (v_step.wrapping_mul(dy).wrapping_add(v_base)) >> 8;
        if v < 0 {
            v = 0;
        }
        if v >= v_max {
            v = v_max - 1;
        }

        let row = read_u32_le(base, row_ptrs + (v as u32) * 4);
        let cell_addr = row.wrapping_add((u as u32) << 4);
        if !within(cell_addr, 2, mem_len) {
            return Err(esi);
        }
        let color = read_u16_le(base, cell_addr);

        let f1c = read_u32_le(base, esi + 0x0c).wrapping_add(arg_c);
        let mut f24 = read_u32_le(base, esi + 0x08);
        if dec_flag {
            f24 = f24.wrapping_sub(1);
            if f24 == 0 {
                f24 = 1;
            }
        }
        write_u32_le(base, esi + 0x1c, f1c);
        write_u32_le(base, esi + 0x18, y);
        write_u32_le(base, esi + 0x24, f24);
        write_u16_le(base, esi + 0x20, color);

        esi += 40;
    }
    Ok(())
}

/// `op = 25`: Mid-function block-jump kernel `0x49d957 -> 0x49d9e7` inside `0x49d914`.
fn iso_uv_span<H: KernelHost>(caller: &mut H) -> i32 {
    let ebp = get_reg(caller, EBP);
    let ebx = get_reg(caller, EBX);
    let esi = get_reg(caller, ESI);
    let edi = get_reg(caller, EDI);

    let data = caller.k_mem_mut();
    let mem_len = data.len();
    if !within(ebp, 0x24, mem_len) || !within(ebx, 0x14, mem_len) {
        UVSPAN_FB.fetch_add(1, Ordering::Relaxed);
        return 0;
    }

    let base = data.as_mut_ptr();
    let (end, arg_c, arg_10, scale_i32, u_params, v_params) = unsafe {
        (
            read_u32_le(base, ebx + 0x10),
            read_u32_le(base, ebp + 0x0c),
            read_u32_le(base, ebp + 0x10),
            read_u32_le(base, ebp + 0x14) as i32,
            read_u32_le(base, ebp + 0x1c),
            read_u32_le(base, ebp + 0x20),
        )
    };

    match unsafe {
        iso_uv_span_inner(
            base, mem_len, esi, end, edi, arg_c, arg_10, scale_i32, u_params, v_params,
        )
    } {
        Ok(()) => {
            set_reg(caller, ESI, end);
            UVSPAN_OK.fetch_add(1, Ordering::Relaxed);
            1
        }
        Err(cur_esi) => {
            set_reg(caller, ESI, cur_esi);
            UVSPAN_FB.fetch_add(1, Ordering::Relaxed);
            0
        }
    }
}

/// Core inner implementation for `op = 26` (`0x5c10f4 -> 0x5c110a` inside `0x5c10b4`).
/// Pure read-only linear search over a 32-byte `Entry32` vector (`cur..end`, stride `0x20`),
/// matching `0x5c163f` -> `0x4317d5` (`memcmp` on `{+0x0c: begin, +0x10: end}`) + `u32` tag at `+0x1c`.
/// Returns `Some(found_or_end_ptr)` on success, or `None` to fall back safely.
#[inline]
unsafe fn entry32_vec_find_inner(
    base: *const u8,
    mem_len: usize,
    cur: u32,
    end: u32,
    needle: u32,
) -> Option<u32> {
    if cur == end {
        return Some(end);
    }
    if end < cur {
        return None;
    }
    let span = end - cur;
    if (span & 0x1f) != 0 || !within(cur, span, mem_len) || !within(needle, 0x20, mem_len) {
        return None;
    }

    let needle_begin = read_u32_le(base, needle + 0x0c);
    let needle_end = read_u32_le(base, needle + 0x10);
    let needle_len = needle_end.wrapping_sub(needle_begin);
    let needle_tag = read_u32_le(base, needle + 0x1c);
    if needle_len > 0 && !within(needle_begin, needle_len, mem_len) {
        return None;
    }
    let needle_slice = if needle_len > 0 {
        std::slice::from_raw_parts(base.add(needle_begin as usize), needle_len as usize)
    } else {
        &[]
    };

    let mut p = cur;
    while p < end {
        let e_begin = read_u32_le(base, p + 0x0c);
        let e_end = read_u32_le(base, p + 0x10);
        let e_len = e_end.wrapping_sub(e_begin);
        if e_len == needle_len {
            let e_tag = read_u32_le(base, p + 0x1c);
            if e_tag == needle_tag {
                if e_len == 0 {
                    return Some(p);
                }
                if !within(e_begin, e_len, mem_len) {
                    return None;
                }
                let e_slice =
                    std::slice::from_raw_parts(base.add(e_begin as usize), e_len as usize);
                if e_slice == needle_slice {
                    return Some(p);
                }
            }
        }
        p += 0x20;
    }
    Some(end)
}

/// `op = 26`: Mid-function block-jump kernel `0x5c10f4 -> 0x5c110a` inside `0x5c10b4`.
/// Eliminates `0x4317d5` (8.94%) + `0x5c10f4` (8.88%) + `0x5c163f` (8.40%) + `0x636310` (0.65%).
fn entry32_vec_find<H: KernelHost>(caller: &mut H) -> i32 {
    let ebp = get_reg(caller, EBP);
    let ebx = get_reg(caller, EBX);

    let data = caller.k_mem_mut();
    let mem_len = data.len();
    if ebp < 0x14 || !within(ebp - 0x14, 0x08, mem_len) {
        ENTRY32_FB.fetch_add(1, Ordering::Relaxed);
        return 0;
    }

    let base = data.as_ptr();
    let (end, needle) = unsafe { (read_u32_le(base, ebp - 0x14), read_u32_le(base, ebp - 0x10)) };

    match unsafe { entry32_vec_find_inner(base, mem_len, ebx, end, needle) } {
        Some(found) => {
            set_reg(caller, EBX, found);
            ENTRY32_OK.fetch_add(1, Ordering::Relaxed);
            1
        }
        None => {
            ENTRY32_FB.fetch_add(1, Ordering::Relaxed);
            0
        }
    }
}

/// Core inner implementation for `op = 27` (`0x472947 -> 0x472aa3` inside `0x4728e9`).
/// Pure read-only DFS over 20-byte trie nodes (`nodes_begin..nodes_end`), case-insensitive ASCII
/// matching against `input_ptr[0..input_len]`, returning `Some(best_len)` or `None` to fall back.
#[inline]
unsafe fn trie_string_match_inner(
    base: *const u8,
    mem_len: usize,
    this_ptr: u32,
    str_obj: u32,
    input_len: i32,
) -> Option<i32> {
    if input_len < 0 || !within(this_ptr, 0x10, mem_len) || !within(str_obj, 0x08, mem_len) {
        return None;
    }
    let nodes_begin = read_u32_le(base, this_ptr);
    let nodes_end = read_u32_le(base, this_ptr + 4);
    let str_pool = read_u32_le(base, this_ptr + 0x0c);
    let input_ptr = read_u32_le(base, str_obj + 4);

    let node_count = (nodes_end.wrapping_sub(nodes_begin) as i32) / 20;
    if node_count <= 0 {
        return Some(0);
    }
    let nodes_bytes = (node_count as u32).checked_mul(20)?;
    if !within(nodes_begin, nodes_bytes, mem_len) {
        return None;
    }
    if input_len > 0 && !within(input_ptr, input_len as u32, mem_len) {
        return None;
    }

    let input_slice = if input_len > 0 {
        std::slice::from_raw_parts(base.add(input_ptr as usize), input_len as usize)
    } else {
        &[]
    };

    #[inline(always)]
    fn ascii_lower(b: u8) -> u8 {
        if (0x41..=0x5a).contains(&b) {
            b + 0x20
        } else {
            b
        }
    }

    // Fixed stack array (zero heap alloc): (node_idx, pos, child_slot) matching 12-byte Frame12 in 0x6e5460.
    let mut stack = [(0i32, 0i32, 0i32); 256];
    stack[0] = (0, 0, -1);
    let mut sp: usize = 1;
    let mut best_len: i32 = 0;
    let mut steps: u32 = 0;

    while sp > 0 {
        let (node_idx, pos, _) = stack[sp - 1];
        steps += 1;
        if steps > 65536 {
            return None;
        }
        if node_idx < 0 || node_idx >= node_count || pos < 0 {
            return None;
        }
        let node_addr = nodes_begin + (node_idx as u32) * 20;
        let kind = read_u32_le(base, node_addr + 8) as i32;

        let matched_len: Option<i32> = if kind == 0 || kind == 1 {
            let n_off = read_u32_le(base, node_addr);
            let n_len = read_u32_le(base, node_addr + 4) as i32;
            if n_len < 0 {
                None
            } else {
                let avail = (input_len - pos).max(0);
                let cmp_len = avail.min(n_len) as usize;
                let pool_addr = str_pool.wrapping_add(n_off);
                if cmp_len > 0 && !within(pool_addr, cmp_len as u32, mem_len) {
                    return None;
                }
                let pool_slice = if cmp_len > 0 {
                    std::slice::from_raw_parts(base.add(pool_addr as usize), cmp_len)
                } else {
                    &[]
                };
                let inp_off = pos as usize;
                let mut j = 0usize;
                while j < cmp_len {
                    if ascii_lower(input_slice[inp_off + j]) != ascii_lower(pool_slice[j]) {
                        break;
                    }
                    j += 1;
                }
                if (j as i32) == n_len {
                    Some(n_len)
                } else {
                    None
                }
            }
        } else {
            let wild = kind.wrapping_sub(2);
            if wild >= 0 && (input_len - pos) >= wild {
                Some(wild)
            } else {
                None
            }
        };

        if let Some(mlen) = matched_len {
            let next_pos = pos.wrapping_add(mlen);
            let child0 = read_u32_le(base, node_addr + 0x0c) as i32;
            if child0 != -1 {
                if sp >= stack.len() {
                    return None;
                }
                stack[sp] = (child0, next_pos, 0);
                sp += 1;
                continue;
            }
            if next_pos > best_len {
                best_len = next_pos;
            }
        }

        // Backtrack: matches 0x472a4a..0x472b0e.
        while sp > 0 {
            if sp == 1 {
                sp = 0;
                break;
            }
            let parent_idx = stack[sp - 2].0;
            let parent_addr = nodes_begin + (parent_idx as u32) * 20;
            let child0 = read_u32_le(base, parent_addr + 0x0c) as i32;
            let child1 = read_u32_le(base, parent_addr + 0x10) as i32;
            let top = &mut stack[sp - 1];
            if top.2 == 0 && child0 != child1 {
                top.2 = 1;
                top.0 = child1;
                break;
            }
            sp -= 1;
        }
    }

    Some(best_len)
}

/// `op = 27`: Mid-function block-jump kernel `0x472947 -> 0x472aa3` inside `0x4728e9`.
/// Eliminates `0x472c1a` (4.30%) + `0x472bb6` (2.90%) + `0x472997`/`0x4728e9`/`0x472a89`/`0x4729c2` (7.35%).
fn trie_string_match<H: KernelHost>(caller: &mut H) -> i32 {
    let ebp = get_reg(caller, EBP);

    let data = caller.k_mem_mut();
    let mem_len = data.len();
    if ebp < 0x1c || !within(ebp - 0x1c, 0x28, mem_len) || !within(0x6e5460, 8, mem_len) {
        TRIE_FB.fetch_add(1, Ordering::Relaxed);
        return 0;
    }

    let base = data.as_mut_ptr();
    let (this_ptr, str_obj, input_len) = unsafe {
        (
            read_u32_le(base, ebp - 0x10),
            read_u32_le(base, ebp + 0x08),
            read_u32_le(base, ebp - 0x14) as i32,
        )
    };

    match unsafe { trie_string_match_inner(base, mem_len, this_ptr, str_obj, input_len) } {
        Some(best_len) => {
            unsafe {
                // Clear static stack vector `0x6e5460` (`end = begin`) and store return value at `[ebp-0x1c]`.
                let vec_begin = read_u32_le(base, 0x6e5460);
                write_u32_le(base, 0x6e5464, vec_begin);
                write_u32_le(base, ebp - 0x1c, best_len as u32);
            }
            TRIE_OK.fetch_add(1, Ordering::Relaxed);
            1
        }
        None => {
            TRIE_FB.fetch_add(1, Ordering::Relaxed);
            0
        }
    }
}

/// Core whole-sprite SPR2 Z-buffered blitter shared by `op = 28` (`0x4bbca9`, unclipped)
/// and `op = 29` (`0x4bc7f7`, clipped). Handles all command opcodes (`0x0000`, `0x2000`,
/// `0x4000`, `0x6000`, `0x8000`, `0xa000`) in one native call, eliminating per-span
/// `IsoSpriteZBlit (op=17)` host crossings and `<16`-pixel / alpha Wasm loops.
#[inline]
unsafe fn iso_sprite_z_blit_whole_inner(
    base: *mut u8,
    mem_len: usize,
    color_base: u32,
    color_stride: u32,
    z_base: u32,
    z_stride: u32,
    spr: u32,
    pal: u32,
    z_off: i32,
    z_lut: u32,
    clip: Option<(u32, u32, u32, u32)>,
) -> bool {
    if !within(spr, 0x12, mem_len)
        || !within(pal, 512, mem_len)
        || !within(z_lut, 512, mem_len)
        || !within(BLEND, 32768, mem_len)
    {
        return false;
    }
    let width = read_u16_le(base, spr);
    let height = read_u16_le(base, spr + 2);
    let (vis_y0, vis_h, y_start_ptr, y_end_ptr, clip_left, clip_right) =
        if let Some((cl, ct, cr, cb)) = clip {
            if ct > height || cb > height || cl > width || cr > width {
                return false;
            }
            let vis_h = height.saturating_sub(ct.saturating_add(cb));
            if vis_h == 0 || cl.saturating_add(cr) >= width {
                return true;
            }
            let ys = color_base.wrapping_add(ct.wrapping_mul(color_stride));
            let ye = color_base.wrapping_add(height.wrapping_sub(cb).wrapping_mul(color_stride));
            (ct, vis_h, ys, ye, cl, cr)
        } else {
            if height == 0 || width == 0 {
                return true;
            }
            (0u32, height, 0u32, u32::MAX, 0u32, 0u32)
        };
    let vis_w = width - clip_left - clip_right;
    let c_box_start = color_base
        .wrapping_add(vis_y0.wrapping_mul(color_stride))
        .wrapping_add(clip_left.wrapping_mul(2));
    let z_box_start = z_base
        .wrapping_add(vis_y0.wrapping_mul(z_stride))
        .wrapping_add(clip_left.wrapping_mul(2));
    let Some(c_box) = (vis_h - 1)
        .checked_mul(color_stride)
        .and_then(|v| v.checked_add(vis_w.wrapping_mul(2)))
    else {
        return false;
    };
    let Some(z_box) = (vis_h - 1)
        .checked_mul(z_stride)
        .and_then(|v| v.checked_add(vis_w.wrapping_mul(2)))
    else {
        return false;
    };
    if !within(c_box_start, c_box, mem_len)
        || !within(z_box_start, z_box, mem_len)
        || !disjoint(c_box_start, c_box, pal, 512)
        || !disjoint(c_box_start, c_box, z_lut, 512)
        || !disjoint(c_box_start, c_box, BLEND, 32768)
        || !disjoint(z_box_start, z_box, pal, 512)
        || !disjoint(z_box_start, z_box, z_lut, 512)
        || !disjoint(z_box_start, z_box, BLEND, 32768)
        || !disjoint(c_box_start, c_box, z_box_start, z_box)
    {
        return false;
    }

    let blend_ptr = base.add(BLEND as usize) as *const u8;

    // Optional multi-core horizontal-band fast path for large SPR2 sprites (`--parallel-iso`).
    if crate::iso_parallel::is_parallel_iso_enabled() {
        let max_bands = crate::iso_parallel::pool_max_bands();
        if max_bands >= 2
            && vis_h >= 8
            && u64::from(vis_h) * u64::from(vis_w) >= 1024
            && color_stride >= width.wrapping_mul(2)
            && z_stride >= width.wrapping_mul(2)
            && color_stride > 0
            && z_stride > 0
            && (spr & 1) == 0
        {
            let c_box_end = u64::from(c_box_start) + u64::from(c_box);
            let z_box_end = u64::from(z_box_start) + u64::from(z_box);
            let vis_w_bytes = vis_w.wrapping_mul(2);
            let clip_left_bytes = clip_left.wrapping_mul(2);
            #[derive(Clone, Copy)]
            struct Spr2RowSpan {
                src_start: u32,
                src_end: u32,
                cur_c: u32,
                cur_z: u32,
                x_clip_lo: u32,
                x_clip_hi: u32,
            }
            const EMPTY_ROW: Spr2RowSpan = Spr2RowSpan {
                src_start: 0,
                src_end: 0,
                cur_c: 0,
                cur_z: 0,
                x_clip_lo: 0,
                x_clip_hi: u32::MAX,
            };
            let mut row_spans = [EMPTY_ROW; 512];
            let mut num_rows = 0usize;
            let mut scan_ok = true;
            let mut s_src = spr.wrapping_add(0x10);
            let mut s_next_c = color_base;
            let mut s_next_z = z_base;
            let mut s_cur_c = color_base;
            let mut s_cur_z = z_base;
            let mut prev_c: Option<u32> = None;
            let mut prev_z: Option<u32> = None;
            let mut scan_steps = 0u32;

            loop {
                scan_steps += 1;
                if scan_steps > 4096 || !within(s_src, 2, mem_len) {
                    scan_ok = false;
                    break;
                }
                let word = read_u16_le(base, s_src);
                s_src = s_src.wrapping_add(2);
                let op = word & 0xe000;
                let count = word & 0x1fff;
                match op {
                    0x0000 => {
                        if count < 2 || !within(s_src, count - 2, mem_len) {
                            scan_ok = false;
                            break;
                        }
                        let r_start = s_src;
                        let r_end = s_src.wrapping_add(count - 2);
                        if (r_start & 1) != 0 || (r_end & 1) != 0 {
                            scan_ok = false;
                            break;
                        }
                        s_src = r_end;
                        s_cur_c = s_next_c;
                        s_cur_z = s_next_z;
                        s_next_c = s_next_c.wrapping_add(color_stride);
                        s_next_z = s_next_z.wrapping_add(z_stride);
                        if clip.is_some() {
                            if s_cur_c < y_start_ptr {
                                continue;
                            }
                            if s_cur_c >= y_end_ptr {
                                break;
                            }
                        }
                        if num_rows >= row_spans.len() {
                            scan_ok = false;
                            break;
                        }
                        if let (Some(pc), Some(pz)) = (prev_c, prev_z) {
                            if pc.checked_add(color_stride).map_or(true, |min_c| s_cur_c < min_c)
                                || pz.checked_add(z_stride).map_or(true, |min_z| s_cur_z < min_z)
                            {
                                scan_ok = false;
                                break;
                            }
                        }
                        // Ensure every row's writable color and Z span stays strictly inside
                        // `[c_box_start, c_box_end)` and `[z_box_start, z_box_end)` proven disjoint
                        // from `spr`, `pal`, `z_lut`, `BLEND`, and each other.
                        let Some(row_c_lo) = s_cur_c.checked_add(clip_left_bytes) else {
                            scan_ok = false;
                            break;
                        };
                        let Some(row_z_lo) = s_cur_z.checked_add(clip_left_bytes) else {
                            scan_ok = false;
                            break;
                        };
                        if row_c_lo < c_box_start
                            || u64::from(row_c_lo) + u64::from(vis_w_bytes) > c_box_end
                            || row_z_lo < z_box_start
                            || u64::from(row_z_lo) + u64::from(vis_w_bytes) > z_box_end
                        {
                            scan_ok = false;
                            break;
                        }
                        prev_c = Some(s_cur_c);
                        prev_z = Some(s_cur_z);
                        let (x_lo, x_hi) = if clip.is_some() {
                            (
                                s_cur_c.wrapping_add(clip_left.wrapping_mul(2)),
                                s_cur_c.wrapping_add(width.wrapping_sub(clip_right).wrapping_mul(2)),
                            )
                        } else {
                            (0u32, u32::MAX)
                        };
                        row_spans[num_rows] = Spr2RowSpan {
                            src_start: r_start,
                            src_end: r_end,
                            cur_c: s_cur_c,
                            cur_z: s_cur_z,
                            x_clip_lo: x_lo,
                            x_clip_hi: x_hi,
                        };
                        num_rows += 1;
                    }
                    0x8000 => {
                        if count == 0 {
                            scan_ok = false;
                            break;
                        }
                        let n = count.wrapping_sub(1);
                        s_cur_c = s_cur_c.wrapping_add(n.wrapping_mul(color_stride));
                        s_next_c = s_next_c.wrapping_add(count.wrapping_mul(color_stride));
                        s_cur_z = s_cur_z.wrapping_add(n.wrapping_mul(z_stride));
                        s_next_z = s_next_z.wrapping_add(count.wrapping_mul(z_stride));
                    }
                    0xa000 => break,
                    _ => {
                        scan_ok = false;
                        break;
                    }
                }
            }

            let spr_bytes = s_src.wrapping_sub(spr);
            if scan_ok
                && num_rows >= 8
                && disjoint(c_box_start, c_box, spr, spr_bytes)
                && disjoint(z_box_start, z_box, spr, spr_bytes)
            {
                let active_bands = (num_rows / 4).clamp(2, max_bands);
                let has_clip = clip.is_some();
                let base_ptr = crate::iso_parallel::SendSyncPtr(base);
                let all_ok = AtomicBool::new(true);
                let rows_slice = &row_spans[..num_rows];
                crate::iso_parallel::record_sprite_parallel();
                crate::iso_parallel::dispatch_bands(active_bands, &|band_idx| {
                    let (r0, r1) =
                        crate::iso_parallel::band_range_usize(num_rows, active_bands, band_idx);
                    let b = base_ptr.as_ptr();
                    let bp = b.add(BLEND as usize) as *const u8;
                    for row in &rows_slice[r0..r1] {
                        let mut src = row.src_start;
                        let mut cur_c = row.cur_c;
                        let mut cur_z = row.cur_z;
                        let row_c_lo = row.cur_c.wrapping_add(clip_left_bytes);
                        let row_c_hi = row_c_lo.wrapping_add(vis_w_bytes);
                        let row_z_lo = row.cur_z.wrapping_add(clip_left_bytes);
                        let row_z_hi = row_z_lo.wrapping_add(vis_w_bytes);
                        let x_clip_lo = row.x_clip_lo;
                        let x_clip_hi = row.x_clip_hi;
                        while src < row.src_end {
                            if src.wrapping_add(2) > row.src_end {
                                all_ok.store(false, Ordering::Relaxed);
                                return;
                            }
                            let word = read_u16_le(b, src);
                            src = src.wrapping_add(2);
                            let op = word & 0xe000;
                            let count = word & 0x1fff;
                            match op {
                                0x6000 => {
                                    let bytes = count << 1;
                                    cur_c = cur_c.wrapping_add(bytes);
                                    cur_z = cur_z.wrapping_add(bytes);
                                }
                                0x2000 => {
                                    let span_bytes = count << 1;
                                    if src.wrapping_add(span_bytes) > row.src_end {
                                        all_ok.store(false, Ordering::Relaxed);
                                        return;
                                    }
                                    if count == 0 {
                                        continue;
                                    }
                                    let span_end = cur_c.wrapping_add(span_bytes);
                                    let (left_skip, right_skip) = if has_clip
                                        && (cur_c < x_clip_lo || span_end >= x_clip_hi)
                                    {
                                        if span_end <= x_clip_lo || cur_c >= x_clip_hi {
                                            src = src.wrapping_add(span_bytes);
                                            cur_c = span_end;
                                            cur_z = cur_z.wrapping_add(span_bytes);
                                            continue;
                                        }
                                        let rs = if span_end > x_clip_hi {
                                            (span_end - x_clip_hi) >> 1
                                        } else {
                                            0
                                        };
                                        let ls = if cur_c < x_clip_lo {
                                            (x_clip_lo - cur_c) >> 1
                                        } else {
                                            0
                                        };
                                        (ls, rs)
                                    } else {
                                        (0, 0)
                                    };
                                    let vis = count.saturating_sub(left_skip + right_skip);
                                    let ls_b = left_skip << 1;
                                    let vis_b = vis << 1;
                                    let rs_b = right_skip << 1;
                                    let mut sp = src.wrapping_add(ls_b);
                                    let mut cp = cur_c.wrapping_add(ls_b);
                                    let mut zp = cur_z.wrapping_add(ls_b);
                                    if vis > 0
                                        && (cp < row_c_lo
                                            || cp.checked_add(vis_b).map_or(true, |end| end > row_c_hi)
                                            || zp < row_z_lo
                                            || zp.checked_add(vis_b).map_or(true, |end| end > row_z_hi)
                                            || !within(cp, vis_b, mem_len)
                                            || !within(zp, vis_b, mem_len))
                                    {
                                        all_ok.store(false, Ordering::Relaxed);
                                        return;
                                    }
                                    for _ in 0..vis {
                                        let z_idx = u32::from(*b.add(sp as usize));
                                        let p_idx = u32::from(*b.add(sp as usize + 1));
                                        let z_new = (read_u16_le(b, z_lut + (z_idx << 1)) as i16 as i32)
                                            .wrapping_add(z_off);
                                        let z_dst = read_u16_le(b, zp) as i32;
                                        if z_new <= z_dst {
                                            write_u16_le(b, zp, z_new as u32);
                                            let col = read_u16_le(b, pal + (p_idx << 1));
                                            write_u16_le(b, cp, col);
                                        }
                                        sp = sp.wrapping_add(2);
                                        cp = cp.wrapping_add(2);
                                        zp = zp.wrapping_add(2);
                                    }
                                    src = sp.wrapping_add(rs_b);
                                    cur_c = cp.wrapping_add(rs_b);
                                    cur_z = zp.wrapping_add(rs_b);
                                }
                                0x4000 => {
                                    let raw_bytes = count.wrapping_mul(3);
                                    let after_raw = src.wrapping_add(raw_bytes);
                                    let after_pad = after_raw.wrapping_add(after_raw & 1);
                                    if after_raw < src || after_pad < after_raw || after_pad > row.src_end {
                                        all_ok.store(false, Ordering::Relaxed);
                                        return;
                                    }
                                    let span_bytes = count << 1;
                                    if count == 0 {
                                        continue;
                                    }
                                    let span_end = cur_c.wrapping_add(span_bytes);
                                    let (left_skip, right_skip) = if has_clip
                                        && (cur_c < x_clip_lo || span_end >= x_clip_hi)
                                    {
                                        if span_end <= x_clip_lo || cur_c >= x_clip_hi {
                                            src = src.wrapping_add(raw_bytes);
                                            src = src.wrapping_add(src & 1);
                                            cur_c = span_end;
                                            cur_z = cur_z.wrapping_add(span_bytes);
                                            continue;
                                        }
                                        let rs = if span_end > x_clip_hi {
                                            (span_end - x_clip_hi) >> 1
                                        } else {
                                            0
                                        };
                                        let ls = if cur_c < x_clip_lo {
                                            (x_clip_lo - cur_c) >> 1
                                        } else {
                                            0
                                        };
                                        (ls, rs)
                                    } else {
                                        (0, 0)
                                    };
                                    let vis = count.saturating_sub(left_skip + right_skip);
                                    let ls_2 = left_skip << 1;
                                    let vis_2 = vis << 1;
                                    let rs_2 = right_skip << 1;
                                    let mut sp = src.wrapping_add(left_skip.wrapping_mul(3));
                                    let mut cp = cur_c.wrapping_add(ls_2);
                                    let mut zp = cur_z.wrapping_add(ls_2);
                                    if vis > 0
                                        && (cp < row_c_lo
                                            || cp.checked_add(vis_2).map_or(true, |end| end > row_c_hi)
                                            || zp < row_z_lo
                                            || zp.checked_add(vis_2).map_or(true, |end| end > row_z_hi)
                                            || !within(cp, vis_2, mem_len)
                                            || !within(zp, vis_2, mem_len))
                                    {
                                        all_ok.store(false, Ordering::Relaxed);
                                        return;
                                    }
                                    for _ in 0..vis {
                                        let z_idx = u32::from(*b.add(sp as usize));
                                        let p_idx = u32::from(*b.add(sp as usize + 1));
                                        let alpha = *b.add(sp as usize + 2);
                                        let z_new = (read_u16_le(b, z_lut + (z_idx << 1)) as i16 as i32)
                                            .wrapping_add(z_off);
                                        let z_dst = read_u16_le(b, zp) as i32;
                                        if z_new <= z_dst && alpha > 7 {
                                            write_u16_le(b, zp, z_new as u32);
                                            let src_c = read_u16_le(b, pal + (p_idx << 1));
                                            if alpha >= 0xf8 {
                                                write_u16_le(b, cp, src_c);
                                            } else {
                                                let dst_c = read_u16_le(b, cp);
                                                let t1 = u32::from(alpha & 0x1f) << 5;
                                                let (blended, _, _, _) =
                                                    blend_channels(bp, src_c, dst_c, t1);
                                                write_u16_le(b, cp, blended);
                                            }
                                        }
                                        sp = sp.wrapping_add(3);
                                        cp = cp.wrapping_add(2);
                                        zp = zp.wrapping_add(2);
                                    }
                                    src = sp.wrapping_add(right_skip.wrapping_mul(3));
                                    src = src.wrapping_add(src & 1);
                                    cur_c = cp.wrapping_add(rs_2);
                                    cur_z = zp.wrapping_add(rs_2);
                                }
                                0xa000 => break,
                                _ => {}
                            }
                        }
                    }
                });
                return all_ok.load(Ordering::Relaxed);
            }
        }
        crate::iso_parallel::record_small_fallback();
    }
    let mut src = spr.wrapping_add(0x10);
    let mut next_c = color_base;
    let mut next_z = z_base;
    let mut cur_c = color_base;
    let mut cur_z = z_base;

    let mut x_clip_lo = 0u32;
    let mut x_clip_hi = u32::MAX;
    let mut row_active = false;
    let mut steps = 0u32;

    loop {
        steps += 1;
        if steps > 65536 || !within(src, 2, mem_len) {
            return false;
        }
        let word = read_u16_le(base, src);
        src = src.wrapping_add(2);
        let op = word & 0xe000;
        let count = word & 0x1fff;

        match op {
            0x0000 => {
                // Start of row
                cur_c = next_c;
                cur_z = next_z;
                next_c = next_c.wrapping_add(color_stride);
                next_z = next_z.wrapping_add(z_stride);
                if clip.is_some() {
                    if cur_c < y_start_ptr {
                        if count < 2 {
                            return false;
                        }
                        src = src.wrapping_add(count - 2);
                        continue;
                    }
                    if cur_c >= y_end_ptr {
                        break;
                    }
                    x_clip_lo = cur_c.wrapping_add(clip_left.wrapping_mul(2));
                    x_clip_hi = cur_c.wrapping_add(width.wrapping_sub(clip_right).wrapping_mul(2));
                }
                row_active = true;
            }
            0x8000 => {
                // Skip `count` empty rows
                let n = count.wrapping_sub(1);
                cur_c = cur_c.wrapping_add(n.wrapping_mul(color_stride));
                next_c = next_c.wrapping_add(count.wrapping_mul(color_stride));
                cur_z = cur_z.wrapping_add(n.wrapping_mul(z_stride));
                next_z = next_z.wrapping_add(count.wrapping_mul(z_stride));
                row_active = false;
            }
            0x6000 => {
                // Transparent pixel skip
                let bytes = count << 1;
                cur_c = cur_c.wrapping_add(bytes);
                cur_z = cur_z.wrapping_add(bytes);
            }
            0x2000 => {
                // Opaque Z+color span (2 bytes per pixel: [z_idx, pal_idx])
                let span_bytes = count << 1;
                if !within(src, span_bytes, mem_len) {
                    return false;
                }
                if !row_active || count == 0 {
                    src = src.wrapping_add(span_bytes);
                    cur_c = cur_c.wrapping_add(span_bytes);
                    cur_z = cur_z.wrapping_add(span_bytes);
                    continue;
                }
                let span_end = cur_c.wrapping_add(span_bytes);
                let (left_skip, right_skip) = if clip.is_some()
                    && (cur_c < x_clip_lo || span_end >= x_clip_hi)
                {
                    if span_end <= x_clip_lo || cur_c >= x_clip_hi {
                        src = src.wrapping_add(span_bytes);
                        cur_c = span_end;
                        cur_z = cur_z.wrapping_add(span_bytes);
                        continue;
                    }
                    let rs = if span_end > x_clip_hi {
                        (span_end - x_clip_hi) >> 1
                    } else {
                        0
                    };
                    let ls = if cur_c < x_clip_lo {
                        (x_clip_lo - cur_c) >> 1
                    } else {
                        0
                    };
                    (ls, rs)
                } else {
                    (0, 0)
                };
                let vis = count.saturating_sub(left_skip + right_skip);
                let ls_b = left_skip << 1;
                let vis_b = vis << 1;
                let rs_b = right_skip << 1;
                let mut sp = src.wrapping_add(ls_b);
                let mut cp = cur_c.wrapping_add(ls_b);
                let mut zp = cur_z.wrapping_add(ls_b);
                if vis > 0 && (!within(cp, vis_b, mem_len) || !within(zp, vis_b, mem_len)) {
                    return false;
                }
                for _ in 0..vis {
                    let z_idx = u32::from(*base.add(sp as usize));
                    let p_idx = u32::from(*base.add(sp as usize + 1));
                    let z_new = (read_u16_le(base, z_lut + (z_idx << 1)) as i16 as i32)
                        .wrapping_add(z_off);
                    let z_dst = read_u16_le(base, zp) as i32;
                    if z_new <= z_dst {
                        write_u16_le(base, zp, z_new as u32);
                        let col = read_u16_le(base, pal + (p_idx << 1));
                        write_u16_le(base, cp, col);
                    }
                    sp = sp.wrapping_add(2);
                    cp = cp.wrapping_add(2);
                    zp = zp.wrapping_add(2);
                }
                src = sp.wrapping_add(rs_b);
                cur_c = cp.wrapping_add(rs_b);
                cur_z = zp.wrapping_add(rs_b);
            }
            0x4000 => {
                // Alpha+Z+color span (3 bytes per pixel: [z_idx, pal_idx, alpha], 2-byte aligned at end)
                let raw_bytes = count.wrapping_mul(3);
                let pad_bytes = raw_bytes + (count & 1);
                if !within(src, pad_bytes, mem_len) {
                    return false;
                }
                let span_bytes = count << 1;
                if !row_active || count == 0 {
                    src = src.wrapping_add(raw_bytes);
                    src = src.wrapping_add(src & 1);
                    cur_c = cur_c.wrapping_add(span_bytes);
                    cur_z = cur_z.wrapping_add(span_bytes);
                    continue;
                }
                let span_end = cur_c.wrapping_add(span_bytes);
                let (left_skip, right_skip) = if clip.is_some()
                    && (cur_c < x_clip_lo || span_end >= x_clip_hi)
                {
                    if span_end <= x_clip_lo || cur_c >= x_clip_hi {
                        src = src.wrapping_add(raw_bytes);
                        src = src.wrapping_add(src & 1);
                        cur_c = span_end;
                        cur_z = cur_z.wrapping_add(span_bytes);
                        continue;
                    }
                    let rs = if span_end > x_clip_hi {
                        (span_end - x_clip_hi) >> 1
                    } else {
                        0
                    };
                    let ls = if cur_c < x_clip_lo {
                        (x_clip_lo - cur_c) >> 1
                    } else {
                        0
                    };
                    (ls, rs)
                } else {
                    (0, 0)
                };
                let vis = count.saturating_sub(left_skip + right_skip);
                let ls_2 = left_skip << 1;
                let vis_2 = vis << 1;
                let rs_2 = right_skip << 1;
                let mut sp = src.wrapping_add(left_skip.wrapping_mul(3));
                let mut cp = cur_c.wrapping_add(ls_2);
                let mut zp = cur_z.wrapping_add(ls_2);
                if vis > 0 && (!within(cp, vis_2, mem_len) || !within(zp, vis_2, mem_len)) {
                    return false;
                }
                for _ in 0..vis {
                    let z_idx = u32::from(*base.add(sp as usize));
                    let p_idx = u32::from(*base.add(sp as usize + 1));
                    let alpha = *base.add(sp as usize + 2);
                    let z_new = (read_u16_le(base, z_lut + (z_idx << 1)) as i16 as i32)
                        .wrapping_add(z_off);
                    let z_dst = read_u16_le(base, zp) as i32;
                    if z_new <= z_dst && alpha > 7 {
                        write_u16_le(base, zp, z_new as u32);
                        let src_c = read_u16_le(base, pal + (p_idx << 1));
                        if alpha >= 0xf8 {
                            write_u16_le(base, cp, src_c);
                        } else {
                            let dst_c = read_u16_le(base, cp);
                            let t1 = u32::from(alpha & 0x1f) << 5;
                            let (blended, _, _, _) = blend_channels(blend_ptr, src_c, dst_c, t1);
                            write_u16_le(base, cp, blended);
                        }
                    }
                    sp = sp.wrapping_add(3);
                    cp = cp.wrapping_add(2);
                    zp = zp.wrapping_add(2);
                }
                src = sp.wrapping_add(right_skip.wrapping_mul(3));
                src = src.wrapping_add(src & 1);
                cur_c = cp.wrapping_add(rs_2);
                cur_z = zp.wrapping_add(rs_2);
            }
            0xa000 => break,
            _ => {}
        }
    }

    true
}

/// `op = 28` (`0x4bbca9`, unclipped, `cdecl`) and `op = 29` (`0x4bc7f7`, clipped, `cdecl`).
fn iso_sprite_z_blit_whole<H: KernelHost>(caller: &mut H, clipped: bool) -> i32 {
    let esp = get_reg(caller, ESP);

    let data = caller.k_mem_mut();
    let mem_len = data.len();
    let args_bytes = if clipped { 32 } else { 28 };
    if !within(esp, args_bytes, mem_len) {
        SPR_ZWHOLE_FB.fetch_add(1, Ordering::Relaxed);
        return 0;
    }

    let base = data.as_mut_ptr();
    let (ret_addr, c_surf, z_surf, spr, pal, z_off, z_lut, clip_ptr) = unsafe {
        (
            read_u32_le(base, esp),
            read_u32_le(base, esp + 4),
            read_u32_le(base, esp + 8),
            read_u32_le(base, esp + 12),
            read_u32_le(base, esp + 16),
            read_u32_le(base, esp + 20) as i32,
            read_u32_le(base, esp + 24),
            if clipped {
                read_u32_le(base, esp + 28)
            } else {
                0
            },
        )
    };
    if !within(c_surf, 8, mem_len) || !within(z_surf, 8, mem_len) {
        SPR_ZWHOLE_FB.fetch_add(1, Ordering::Relaxed);
        return 0;
    }
    let clip = if clipped {
        if !within(clip_ptr, 16, mem_len) {
            SPR_ZWHOLE_FB.fetch_add(1, Ordering::Relaxed);
            return 0;
        }
        unsafe {
            Some((
                read_u32_le(base, clip_ptr),
                read_u32_le(base, clip_ptr + 4),
                read_u32_le(base, clip_ptr + 8),
                read_u32_le(base, clip_ptr + 12),
            ))
        }
    } else {
        None
    };

    let (color_base, color_stride, z_base, z_stride) = unsafe {
        (
            read_u32_le(base, c_surf),
            read_u32_le(base, c_surf + 4).wrapping_mul(2),
            read_u32_le(base, z_surf),
            read_u32_le(base, z_surf + 4).wrapping_mul(2),
        )
    };

    if unsafe {
        iso_sprite_z_blit_whole_inner(
            base,
            mem_len,
            color_base,
            color_stride,
            z_base,
            z_stride,
            spr,
            pal,
            z_off,
            z_lut,
            clip,
        )
    } {
        SPR_ZWHOLE_OK.fetch_add(1, Ordering::Relaxed);
        set_reg(caller, ACTUAL_RETURN, ret_addr);
        set_reg(caller, ESP, esp.wrapping_add(4));
        1
    } else {
        SPR_ZWHOLE_FB.fetch_add(1, Ordering::Relaxed);
        0
    }
}

const GLOBAL_COLOR_PITCH: u32 = 0x6f0bbc;
const GLOBAL_CLIP_RECT: u32 = 0x6f0bc0;
const GLOBAL_COLOR_PTR: u32 = 0x6f0bcc;
const GLOBAL_Z_PTR: u32 = 0x6f0bd0;
pub(crate) const GLOBAL_CAM_X: u32 = 0x6f0080;
pub(crate) const GLOBAL_CAM_Y: u32 = 0x6f0084;
const GLOBAL_ZOOM: u32 = 0x6f0088;
const GLOBAL_SCROLLING: u32 = 0x6e4870;
const GLOBAL_SCROLL_TIMER_SAVED: u32 = 0x6fe838;
const GLOBAL_LOT_ROT_ROOT: u32 = 0x6e54d8;
const GLOBAL_UI_ROOT: u32 = 0x6f2a08;

/// Pure safety check for `op = 30` (`Pass0DrawSkip` at `0x4ad3ba` inside `0x4ad0c7`).
/// Returns `Some(saved_esi)` when it is 100% provably safe to skip the redundant Pass 0
/// `0x4ad3ba..0x4ad595` tile/roof loop and jump straight to `0x4ad59c`.
fn pass0_draw_skip_check(data: &[u8], ebp: u32) -> Option<u32> {
    let mem_len = data.len();
    if ebp < 0x20 || !within(ebp - 0x1c, 0x2c, mem_len) {
        return None;
    }
    if !within(GLOBAL_COLOR_PTR, 8, mem_len) {
        return None;
    }
    let base = data.as_ptr();
    unsafe {
        // Strictly guard to the main `HouseViewer::Draw` (`opt_rect == NULL`) path.
        let opt_rect = read_u32_le(base, ebp + 0x0c);
        if opt_rect != 0 {
            return None;
        }
        let draw_ctx = read_u32_le(base, ebp + 0x08);
        if draw_ctx == 0 || !within(draw_ctx, 0x68, mem_len) {
            return None;
        }
        // `flags[0]` must have color (bit 0), Z (bit 1), and bit 2 all clear (Pass 0 = 0x8).
        let flags0 = read_u32_le(base, draw_ctx + 0x58);
        if (flags0 & 0x7) != 0 {
            return None;
        }
        // `flags[3]` must be 0 (not a custom-origin thumbnail render).
        let flags3 = read_u32_le(base, draw_ctx + 0x64);
        if flags3 != 0 {
            return None;
        }
        // Double-confirm both locked framebuffer pointers are NULL (`0x4b038a` left them 0).
        if read_u32_le(base, GLOBAL_COLOR_PTR) != 0 || read_u32_le(base, GLOBAL_Z_PTR) != 0 {
            return None;
        }
        Some(read_u32_le(base, ebp - 0x1c))
    }
}

/// `op = 30`: `0x4ad3ba -> 0x4ad59c` inside `0x4ad0c7` (`HouseViewer::DrawTiles`).
/// Skips the redundant Pass 0 traversal (`bitmask = 0x8`: no color, no Z, color/Z ptrs NULL)
/// after pre-loop dirty-rect clipping (`0x4ad126`), cache flush (`0x4ad69b`), and lock (`0x4b038a`)
/// have already completed, jumping straight to post-loop unlock (`0x4ad59c`).
fn pass0_draw_skip<H: KernelHost>(caller: &mut H) -> i32 {
    if !PASS0_SKIP_ENABLED.load(Ordering::Relaxed) {
        PASS0_SKIP_PASS.fetch_add(1, Ordering::Relaxed);
        return 0;
    }
    let ebp = get_reg(caller, EBP);
    let saved_esi = {
        let data = caller.k_mem();
        pass0_draw_skip_check(data, ebp)
    };
    if let Some(esi_val) = saved_esi {
        set_reg(caller, ESI, esi_val);
        PASS0_SKIP_OK.fetch_add(1, Ordering::Relaxed);
        1
    } else {
        PASS0_SKIP_PASS.fetch_add(1, Ordering::Relaxed);
        0
    }
}

/// `op = 31`: `0x4a8d7c -> 0x4a8d72` inside `0x4a8b45` (`HouseViewer::Draw`).
/// Records live Lot camera telemetry (`cam_x`, `cam_y`, `zoom`, `rotation`, `hud_top_y`)
/// and, when `SIMS_PAN_MODE=smooth`, drives continuous 4-px-aligned direct-delta scrolling
/// via `HouseViewer::SetScrollPos` (`0x4a83dc`) without hijacking the mouse cursor or
/// triggering `StopScrolling`/`InvalidateAll` thrashing.
fn house_viewer_smooth_pan<H: KernelHost>(caller: &mut H) -> i32 {
    use crate::smooth_pan::{GuestPanAction, HUD_TOP_LIVE, HUD_TOP_TALL};

    SMOOTH_PAN_TICKS.fetch_add(1, Ordering::Relaxed);
    let esi = get_reg(caller, ESI);
    let esp = get_reg(caller, ESP);
    let Some(smooth_pan) = caller.k_smooth_pan() else {
        return 0;
    };
    smooth_pan.drain_inline_lod_shadow_skips();

    let (cam_x, cam_y, pending_dx, pending_dy, zoom, rotation, hud_top_y, g_scrolling, can_scroll) = {
        let data = caller.k_mem();
        let mem_len = data.len();
        if esi == 0
            || !within(esi, 0x1c0, mem_len)
            || !within(GLOBAL_CAM_X, 12, mem_len)
            || !within(GLOBAL_SCROLLING, 1, mem_len)
        {
            return 0;
        }
        let base = data.as_ptr();
        unsafe {
            let cam_x = read_u32_le(base, GLOBAL_CAM_X) as i32;
            let cam_y = read_u32_le(base, GLOBAL_CAM_Y) as i32;
            let zoom = read_u32_le(base, GLOBAL_ZOOM);
            let pending_dx = read_u32_le(base, esi + 0x170) as i32;
            let pending_dy = read_u32_le(base, esi + 0x174) as i32;
            let m_initialized = *base.add((esi + 0x178) as usize);
            let m_in_draw = *base.add((esi + 0x179) as usize);
            let g_scrolling = *base.add(GLOBAL_SCROLLING as usize) != 0;

            let rotation = if within(GLOBAL_LOT_ROT_ROOT, 4, mem_len) {
                let rot_root = read_u32_le(base, GLOBAL_LOT_ROT_ROOT);
                if rot_root != 0 && within(rot_root, 0x88, mem_len) {
                    read_u32_le(base, rot_root + 0x84) & 3
                } else {
                    0
                }
            } else {
                0
            };

            // Determine HUD split line from `[[0x6f2a08] + 0xb0] + 0x8` (`0x401f6f`):
            // `2` = Live Mode (100px panel -> `y = 500`), Buy/Build/Options = 150px (`y = 450`).
            let hud_top_y = if within(GLOBAL_UI_ROOT, 4, mem_len) {
                let ui_root = read_u32_le(base, GLOBAL_UI_ROOT);
                if ui_root != 0 && within(ui_root, 0xb4, mem_len) {
                    let mode_obj = read_u32_le(base, ui_root + 0xb0);
                    if mode_obj != 0 && within(mode_obj, 0x0c, mem_len) {
                        let ui_mode = read_u32_le(base, mode_obj + 0x08);
                        if ui_mode == 2 {
                            HUD_TOP_LIVE
                        } else {
                            HUD_TOP_TALL
                        }
                    } else {
                        HUD_TOP_LIVE
                    }
                } else {
                    HUD_TOP_LIVE
                }
            } else {
                HUD_TOP_LIVE
            };

            (
                cam_x,
                cam_y,
                pending_dx,
                pending_dy,
                zoom,
                rotation,
                hud_top_y,
                g_scrolling,
                m_initialized != 0 && m_in_draw == 0,
            )
        }
    };

    if !can_scroll {
        return 0;
    }

    match smooth_pan.guest_house_viewer_tick(
        cam_x,
        cam_y,
        pending_dx,
        pending_dy,
        zoom,
        rotation,
        hud_top_y,
        g_scrolling,
    ) {
        GuestPanAction::None => 0,
        GuestPanAction::StopScrolling => {
            let data = caller.k_mem_mut();
            let mem_len = data.len();
            if within(esi, 0x1c0, mem_len) {
                data[(esi + 0x17a) as usize] = 1;
                SMOOTH_PAN_STOPS.fetch_add(1, Ordering::Relaxed);
            }
            // Fall through to `0x4a8d7c` (`cmp [esi+0x17a], 0; call 0x4b0542`).
            0
        }
        GuestPanAction::ForceInvalidate => {
            let data = caller.k_mem_mut();
            let mem_len = data.len();
            if within(esi, 0x1c0, mem_len)
                && within(GLOBAL_SCROLLING, 1, mem_len)
                && within(GLOBAL_SCROLL_TIMER_SAVED, 4, mem_len)
            {
                unsafe {
                    let base = data.as_mut_ptr();
                    if *base.add(GLOBAL_SCROLLING as usize) == 0 {
                        // Preserve `0x6fe838` across `0x4b0542` (`StopScrolling -> InvalidateAll`),
                        // which restores `[esi+0x1b8]` back to `0x6fe838` and clears `GLOBAL_SCROLLING`.
                        let cur_timer = read_u32_le(base, GLOBAL_SCROLL_TIMER_SAVED);
                        write_u32_le(base, esi + 0x1b8, cur_timer);
                        *base.add(GLOBAL_SCROLLING as usize) = 1;
                    }
                    *base.add((esi + 0x17a) as usize) = 1;
                }
            }
            // Fall through to `0x4a8d7c` so `HouseViewer::Draw` calls `0x4b0542` (`InvalidateAll`).
            0
        }
        GuestPanAction::ScrollTo {
            new_x,
            new_y,
            start_scrolling,
        } => {
            if esp < 16 {
                return 0;
            }
            let new_esp = esp - 8;
            let data = caller.k_mem_mut();
            let mem_len = data.len();
            if !within(new_esp, 8, mem_len)
                || !within(esi, 0x1c0, mem_len)
                || !within(GLOBAL_SCROLLING, 1, mem_len)
                || !within(GLOBAL_SCROLL_TIMER_SAVED, 4, mem_len)
            {
                return 0;
            }
            unsafe {
                let base = data.as_mut_ptr();
                if start_scrolling && *base.add(GLOBAL_SCROLLING as usize) == 0 {
                    // Exact mirror of `0x4b050c` (`HouseViewer::StartScrolling`).
                    let saved = read_u32_le(base, GLOBAL_SCROLL_TIMER_SAVED);
                    write_u32_le(base, esi + 0x1b8, saved);
                    write_u32_le(base, GLOBAL_SCROLL_TIMER_SAVED, 0);
                    *base.add(GLOBAL_SCROLLING as usize) = 1;
                }
                // Stage stack arguments for `0x4a8d72`:
                //   push eax          (arg1 = new_x)
                //   mov ecx, esi      (this = HouseViewer*)
                //   call 0x4a83dc     (ret 0xc pops new_x, new_y, bImmediate=0)
                //   jmp 0x4a8d8b
                write_u32_le(base, new_esp + 4, 0);
                write_u32_le(base, new_esp, new_y as u32);
            }
            set_reg(caller, ESP, new_esp);
            set_reg(caller, EAX, new_x as u32);
            SMOOTH_PAN_SCROLLS.fetch_add(1, Ordering::Relaxed);
            1
        }
    }
}

/// Read all valid 16-byte Win32 `RECT`s `{left, top, right, bottom}` from a `cGZDirtyRectList`
/// (`[list_va+0] = vec_begin`, `[list_va+4] = vec_end`).
#[inline]
unsafe fn collect_dirty_rects(
    base: *const u8,
    mem_len: usize,
    list_va: u32,
    out: &mut Vec<(i32, i32, i32, i32)>,
) {
    if list_va == 0 || !within(list_va, 8, mem_len) {
        return;
    }
    let vec_begin = read_u32_le(base, list_va);
    let vec_end = read_u32_le(base, list_va + 4);
    if vec_begin == 0 || vec_end <= vec_begin || ((vec_end - vec_begin) & 0xf) != 0 {
        return;
    }
    let count = ((vec_end - vec_begin) >> 4).min(256);
    if !within(vec_begin, count * 16, mem_len) {
        return;
    }
    for i in 0..count {
        let p = vec_begin + i * 16;
        let l = read_u32_le(base, p) as i32;
        let t = read_u32_le(base, p + 4) as i32;
        let r = read_u32_le(base, p + 8) as i32;
        let b = read_u32_le(base, p + 12) as i32;
        if l < r && t < b {
            out.push((l, t, r, b));
        }
    }
}

/// `op = 46`: Observer hook at `0x4a90e7` inside `HouseViewer::Draw` (`0x4a8b45`),
/// right after 2D + 3D World rendering finishes and right before `Unlock` (`0x4a90f0`).
/// Captures the clean World RGB565 pixels before `cWinMgr` composites the Curved HUD.
fn world_capture<H: KernelHost>(caller: &mut H) -> i32 {
    let Some(smooth_pan) = caller.k_smooth_pan() else {
        return 0;
    };
    if !smooth_pan.is_gpu_smooth_enabled() {
        return 0;
    }
    let esi = get_reg(caller, ESI);
    let ebp = get_reg(caller, EBP);
    let data = caller.k_mem();
    let mem_len = data.len();
    if esi == 0
        || ebp < 0x14
        || !within(esi, 0x1c0, mem_len)
        || !within(ebp - 0x14, 4, mem_len)
        || !within(GLOBAL_COLOR_PITCH, 0x14, mem_len)
        || !within(GLOBAL_CAM_X, 12, mem_len)
        || !within(GLOBAL_SCROLLING, 1, mem_len)
    {
        return 0;
    }

    let base = data.as_ptr();
    unsafe {
        // `HouseViewer::Draw` (`0x4a8e54..0x4a9167`) runs a 2-pass loop when scrolling:
        // Pass 0 renders only flag `0x8` (no color; `0x4b038a` does not lock or update
        // `GLOBAL_COLOR_PTR`), and Pass 1 renders color (`flags = 0x7`, bit 0 = 1).
        // Mirror `0x4b465e` (`[[ebp - 0x14] + 0x58] & 1`) so Pass 0 never corrupts `world_fb`.
        let flags_ptr = read_u32_le(base, ebp - 0x14);
        if flags_ptr == 0 || !within(flags_ptr, 0x5c, mem_len) {
            return 0;
        }
        if (read_u32_le(base, flags_ptr + 0x58) & 1) == 0 {
            return 0;
        }

        let color_base = read_u32_le(base, GLOBAL_COLOR_PTR);
        let color_pitch = read_u32_le(base, GLOBAL_COLOR_PITCH);
        if color_base == 0 || color_pitch == 0 {
            return 0;
        }
        let clip_top = read_u16_le(base, GLOBAL_CLIP_RECT) as i16;
        let clip_left = read_u16_le(base, GLOBAL_CLIP_RECT + 2) as i16;
        let clip_bottom = read_u16_le(base, GLOBAL_CLIP_RECT + 4) as i16;
        let clip_right = read_u16_le(base, GLOBAL_CLIP_RECT + 6) as i16;
        if clip_left != 0 || clip_top != 0 || clip_right <= 0 || clip_bottom <= 0 {
            return 0;
        }
        let width = clip_right as u32;
        let height = clip_bottom as u32;
        if width > 1920 || height > 1200 || color_pitch < width * 2 {
            return 0;
        }
        let src_bytes = (height - 1).saturating_mul(color_pitch).saturating_add(width * 2);
        if !within(color_base, src_bytes, mem_len) {
            return 0;
        }

        let cam_x = read_u32_le(base, GLOBAL_CAM_X) as i32;
        let cam_y = read_u32_le(base, GLOBAL_CAM_Y) as i32;
        let zoom = read_u32_le(base, GLOBAL_ZOOM);
        let g_scrolling = *base.add(GLOBAL_SCROLLING as usize) != 0;
        let rotation = if within(GLOBAL_LOT_ROT_ROOT, 4, mem_len) {
            let rot_root = read_u32_le(base, GLOBAL_LOT_ROT_ROOT);
            if rot_root != 0 && within(rot_root, 0x88, mem_len) {
                read_u32_le(base, rot_root + 0x84) & 3
            } else {
                0
            }
        } else {
            0
        };

        let mut rects = Vec::with_capacity(16);
        if g_scrolling {
            // During `g_scrolling != 0`, `HouseViewer::Draw` (`0x4a94b8`) skips `[win+0x1ec]`
            // and only renders the newly-exposed L-strip `[esi+0x88]` into `[esi+0x70]`;
            // `[win+0x1d4]`/`[win+0x1ec]` still hold stale pre-scroll rects (which now sit over
            // shifted old HUD pixels in `[esi+0x70]`) until `0x4a9101` clears/replaces them.
            collect_dirty_rects(base, mem_len, esi + 0x88, &mut rects);
        } else {
            // When `g_scrolling == 0`, `HouseViewer::Draw` (`0x4a94f2..0x4a955c`) merges
            // `[esi+0x88]` into `[win+0x1ec]` (`0x5cf10c`) and blits ONLY `[win+0x1ec]` from
            // offscreen `[esi+0x74]` into backbuffer `[esi+0x70]`. Do NOT collect `[win+0x1d4]`
            // (`0x5cf113`), which holds child/UI dirty rects (e.g. Compact HUD clock/money ticks)
            // that `HouseViewer` did not redraw and still contain previous-frame HUD pixels.
            let win = read_u32_le(base, esi + 0x68);
            if win != 0 && within(win, 0x200, mem_len) {
                collect_dirty_rects(base, mem_len, win + 0x1ec, &mut rects);
            }
        }

        let src_slice = &data[color_base as usize..(color_base as usize + src_bytes as usize)];
        if smooth_pan.on_world_captured(
            src_slice,
            color_pitch as usize,
            width,
            height,
            cam_x,
            cam_y,
            zoom,
            rotation,
            &rects,
        ) {
            WORLD_CAPTURE_OK.fetch_add(1, Ordering::Relaxed);
        }
    }
    0
}

/// `op = 47`: Observer hook at `0x5c8eb0` inside `GraphicSystem::UpdateScreen` (`0x5c8e5f`).
/// Atomically publishes the completed DirectDraw primary surface paired with the synchronized
/// clean `world_fb` and per-frame Curved-HUD mask.
fn atomic_frame_publish<H: KernelHost>(caller: &mut H) -> i32 {
    caller.k_publish_atomic_frame();
    ATOMIC_PUBLISH_OK.fetch_add(1, Ordering::Relaxed);
    0
}

// =============================================================================
// Phase D1 — Macro Native Lifting Kernels (`op = 32..=40`)
// =============================================================================

#[inline(always)]
unsafe fn read_f32_bits(base: *const u8, addr: u32) -> f32 {
    f32::from_bits(read_u32_le(base, addr))
}

#[inline(always)]
unsafe fn write_f32_bits(base: *mut u8, addr: u32, v: f32) {
    write_u32_le(base, addr, v.to_bits());
}

/// Pure helper mirroring `0x434ffd` (rotate `(x, y)` tile coordinate via `0x6de81c` LUT).
#[inline(always)]
unsafe fn rot_tile_xy_inner(
    base: *const u8,
    mem_len: usize,
    x: u8,
    y: u8,
    rot: u32,
) -> Option<(u8, u8)> {
    if rot == 0 {
        return Some((x, y));
    }
    let sx = (x as i8) as i32 as u32;
    let sy = (y as i8) as i32 as u32;
    let row = (rot.wrapping_shl(6))
        .wrapping_add(sx)
        .wrapping_sub(0x40);
    let idx = (row.wrapping_shl(6).wrapping_add(sy)).wrapping_shl(1);
    let addr = 0x6de81cu32.wrapping_add(idx);
    if !within(addr, 2, mem_len) {
        return None;
    }
    Some((*base.add(addr as usize), *base.add(addr as usize + 1)))
}

/// Pure helper mirroring `0x4796d9` (`RotTileQuad`: rotate coords and permute 4 altitude bytes).
#[inline]
unsafe fn rot_tile_quad_inner(
    base: *const u8,
    mem_len: usize,
    world: u32,
    x: u8,
    y: u8,
) -> Option<u32> {
    if world == 0 || !within(world, 0x88, mem_len) {
        return None;
    }
    let rot = read_u32_le(base, world + 0x84);
    if rot >= 4 {
        return None;
    }
    let neg_rot = 0u32.wrapping_sub(rot) & 3;
    let (rx, ry) = rot_tile_xy_inner(base, mem_len, x, y, neg_rot)?;
    let grid = read_u32_le(base, world + 0x14);
    if grid == 0 || !within(grid, 0x10, mem_len) {
        return None;
    }
    let rows = read_u32_le(base, grid + 0x0c);
    let rxi = (rx as i8) as i32;
    let ryi = (ry as i8) as i32;
    if rows == 0 || rxi < 0 || ryi < 0 {
        return None;
    }
    let row_slot = rows.wrapping_add((rxi as u32).wrapping_mul(4));
    if !within(row_slot, 4, mem_len) {
        return None;
    }
    let row_ptr = read_u32_le(base, row_slot);
    if row_ptr == 0 {
        return None;
    }
    let quad_addr = row_ptr.wrapping_add((ryi as u32).wrapping_mul(4));
    let perm_addr = 0x6c4eacu32 + rot * 4;
    if !within(quad_addr, 4, mem_len) || !within(perm_addr, 4, mem_len) {
        return None;
    }
    let mut out = [0u8; 4];
    for (i, slot) in out.iter_mut().enumerate() {
        let idx = *base.add(perm_addr as usize + i);
        if idx >= 4 {
            return None;
        }
        *slot = *base.add(quad_addr as usize + idx as usize);
    }
    Some(u32::from_le_bytes(out))
}

/// Core atomic implementation for `op = 32` (`0x4ba5c5`: `SPR2 RLEDecompressor::DecodeRow`).
/// Runs a zero-mutation dry-scan first to verify every read/write is in-bounds and non-aliasing,
/// then executes the exact RLE command loop in native Rust.
unsafe fn spr2_decode_row_inner(
    base: *mut u8,
    mem_len: usize,
    this: u32,
    dst_init: u32,
    out_start_ptr: u32,
) -> Option<u8> {
    if this == 0
        || out_start_ptr == 0
        || !within(this, 0x18, mem_len)
        || !within(out_start_ptr, 4, mem_len)
        || !disjoint(out_start_ptr, 4, this, 0x18)
    {
        return None;
    }
    if *base.add((this + 0x14) as usize) != 0 {
        write_u32_le(base, out_start_ptr, dst_init);
        return Some(0);
    }

    let src_start = read_u32_le(base, this + 0x08);
    let rem_init = read_u32_le(base, this + 0x0c) as i32;

    // Pass 1: dry-scan to validate bounds, termination, and non-aliasing before any mutation.
    const MAX_CMDS: usize = 4096;
    let mut src = src_start;
    let mut dst = dst_init;
    let mut seen_row = false;
    let mut src_min = src_start;
    let mut src_max = src_start;
    let mut write_min = u32::MAX;
    let mut write_max = 0u32;
    let mut any_write = false;
    let mut cmds = 0usize;

    loop {
        if cmds >= MAX_CMDS || !within(src, 2, mem_len) {
            return None;
        }
        cmds += 1;
        let cmd = *base.add(src as usize);
        let count = u32::from(*base.add(src as usize + 1));
        src = src.checked_add(2)?;
        src_max = src_max.max(src);
        match cmd {
            1 => {
                dst = dst.wrapping_add(count);
            }
            2 => {
                if !within(src, 2, mem_len) {
                    return None;
                }
                src = src.checked_add(2)?;
                src_max = src_max.max(src);
                if count > 0 {
                    if !within(dst, count, mem_len) {
                        return None;
                    }
                    let w_end = dst.checked_add(count)?;
                    write_min = write_min.min(dst);
                    write_max = write_max.max(w_end);
                    any_write = true;
                    dst = w_end;
                }
            }
            3 => {
                if count > 0 {
                    if !within(src, count, mem_len) || !within(dst, count, mem_len) {
                        return None;
                    }
                    let w_end = dst.checked_add(count)?;
                    write_min = write_min.min(dst);
                    write_max = write_max.max(w_end);
                    any_write = true;
                    dst = w_end;
                }
                src = src.checked_add(count)?;
                src_max = src_max.max(src);
                src = src.checked_add(1)? & !1u32;
                src_max = src_max.max(src);
            }
            4 => {
                if seen_row {
                    src_min = src_min.min(src.wrapping_sub(2));
                    break;
                }
                if count == 2 {
                    if !within(src, 2, mem_len) {
                        return None;
                    }
                    if *base.add(src as usize) == 5 && *base.add(src as usize + 1) == 0xff {
                        src = src.checked_add(4)?;
                        src_max = src_max.max(src);
                    }
                }
                seen_row = true;
            }
            5 => break,
            9 => {
                let mut rem = rem_init;
                if rem == 0 {
                    if seen_row {
                        src_min = src_min.min(src.wrapping_sub(2));
                        break;
                    }
                    rem = count as i32;
                }
                rem = rem.wrapping_sub(1);
                if rem < 0 {
                    rem = 0;
                }
                if rem != 0 {
                    src_min = src_min.min(src.wrapping_sub(2));
                }
                break;
            }
            _ => break,
        }
    }

    if any_write {
        let w_len = write_max - write_min;
        let s_len = src_max.saturating_sub(src_min);
        if !disjoint(write_min, w_len, this, 0x18)
            || !disjoint(write_min, w_len, out_start_ptr, 4)
            || (s_len > 0 && !disjoint(write_min, w_len, src_min, s_len))
        {
            return None;
        }
    }
    if !disjoint(out_start_ptr, 4, this, 0x18) {
        return None;
    }

    // Pass 2: execute validated command stream atomically.
    write_u32_le(base, out_start_ptr, dst_init);
    let mut src = src_start;
    let mut dst = dst_init;
    let mut seen_row = false;
    let mut has_pixels = 0u8;

    loop {
        let cmd = *base.add(src as usize);
        let count = u32::from(*base.add(src as usize + 1));
        src = src.wrapping_add(2);
        match cmd {
            1 => {
                dst = dst.wrapping_add(count);
            }
            2 => {
                let fill = *base.add(src as usize);
                src = src.wrapping_add(2);
                if count > 0 {
                    std::ptr::write_bytes(base.add(dst as usize), fill, count as usize);
                    dst = dst.wrapping_add(count);
                }
                has_pixels = 1;
            }
            3 => {
                if count > 0 {
                    std::ptr::copy_nonoverlapping(
                        base.add(src as usize),
                        base.add(dst as usize),
                        count as usize,
                    );
                    dst = dst.wrapping_add(count);
                }
                src = (src.wrapping_add(count).wrapping_add(1)) & !1u32;
                has_pixels = 1;
            }
            4 => {
                if seen_row {
                    src = src.wrapping_sub(2);
                    break;
                }
                if count == 2
                    && *base.add(src as usize) == 5
                    && *base.add(src as usize + 1) == 0xff
                {
                    src = src.wrapping_add(4);
                }
                seen_row = true;
            }
            5 => {
                *base.add((this + 0x14) as usize) = 1;
                break;
            }
            9 => {
                let mut rem = rem_init;
                if rem == 0 {
                    if seen_row {
                        src = src.wrapping_sub(2);
                        write_u32_le(base, this + 0x0c, count);
                        break;
                    }
                    rem = count as i32;
                }
                rem = rem.wrapping_sub(1);
                if rem < 0 {
                    rem = 0;
                }
                write_u32_le(base, this + 0x0c, rem as u32);
                if rem != 0 {
                    src = src.wrapping_sub(2);
                }
                break;
            }
            _ => break,
        }
    }
    write_u32_le(base, this + 0x08, src);
    Some(has_pixels)
}

#[cfg(all(test, feature = "jit"))]
pub(crate) fn dispatch_phase_d_kernel_for_test<H: KernelHost>(
    caller: &mut H,
    op: i32,
) -> i32 {
    match op {
        32 => spr2_decode_row(caller),
        33 => iso_wall_flags_rot(caller),
        34 => iso_project_screen_yz(caller),
        35 => iso_tile_to_screen(caller),
        36 => iso_subtile_to_screen(caller),
        37 => aabb_8corner_project(caller),
        38 => iso_project_to_draw_ctx(caller),
        39 => iso_pos_setup_and_project(caller),
        40 => iso_floor_light_lookup(caller),
        41 => iso_z_mask_draw_whole(caller),
        42 => iso_masked_draw_whole(caller),
        43 => iso_floor_tile_whole(caller, false),
        44 => iso_floor_tile_whole(caller, true),
        45 => alpha_blend_lut_init(caller),
        46 => world_capture(caller),
        47 => atomic_frame_publish(caller),
        _ => 0,
    }
}

#[cfg(all(test, feature = "jit"))]
pub(crate) fn d1_ok_count(op: i32) -> u64 {
    match op {
        32 => SPR2_DECODE_OK.load(Ordering::Relaxed),
        33 => WALL_FLAGS_OK.load(Ordering::Relaxed),
        34 => PROJ_SYZ_OK.load(Ordering::Relaxed),
        35 => TILE_SCR_OK.load(Ordering::Relaxed),
        36 => SUBTILE_SCR_OK.load(Ordering::Relaxed),
        37 => AABB8_OK.load(Ordering::Relaxed),
        38 => PROJ_CTX_OK.load(Ordering::Relaxed),
        39 => POS_PROJ_OK.load(Ordering::Relaxed),
        40 => FLOOR_LIGHT_OK.load(Ordering::Relaxed),
        41 => ZMASK_WHOLE_OK.load(Ordering::Relaxed),
        42 => MASKED_WHOLE_OK.load(Ordering::Relaxed),
        43 => FLOOR_UNCLIP_OK.load(Ordering::Relaxed),
        44 => FLOOR_CLIP_OK.load(Ordering::Relaxed),
        45 => BLEND_LUT_OK.load(Ordering::Relaxed),
        _ => 0,
    }
}

#[cfg(all(test, feature = "jit"))]
pub(crate) fn e2_fb_count(op: i32) -> u64 {
    match op {
        41 => ZMASK_WHOLE_FB.load(Ordering::Relaxed),
        42 => MASKED_WHOLE_FB.load(Ordering::Relaxed),
        43 => FLOOR_UNCLIP_FB.load(Ordering::Relaxed),
        44 => FLOOR_CLIP_FB.load(Ordering::Relaxed),
        45 => BLEND_LUT_FB.load(Ordering::Relaxed),
        _ => 0,
    }
}

/// `op = 32`: Whole-function kernel for `0x4ba5c5` (`SPR2 RLEDecompressor::DecodeRow`).
fn spr2_decode_row<H: KernelHost>(caller: &mut H) -> i32 {
    let this = get_reg(caller, ECX);
    let esp = get_reg(caller, ESP);

    let data = caller.k_mem_mut();
    let mem_len = data.len();
    if !within(esp, 12, mem_len) {
        SPR2_DECODE_FB.fetch_add(1, Ordering::Relaxed);
        return 0;
    }

    let base = data.as_mut_ptr();
    let (ret_addr, dst_init, out_start_ptr) = unsafe {
        (
            read_u32_le(base, esp),
            read_u32_le(base, esp + 4),
            read_u32_le(base, esp + 8),
        )
    };
    if KERNEL_PROFILING.load(Ordering::Relaxed) {
        record_spr2_caller_va(ret_addr);
    }
    if let Some(al) = unsafe { spr2_decode_row_inner(base, mem_len, this, dst_init, out_start_ptr) }
    {
        SPR2_DECODE_OK.fetch_add(1, Ordering::Relaxed);
        set_reg(caller, EAX, u32::from(al));
        set_reg(caller, ACTUAL_RETURN, ret_addr);
        set_reg(caller, ESP, esp.wrapping_add(12));
        1
    } else {
        SPR2_DECODE_FB.fetch_add(1, Ordering::Relaxed);
        0
    }
}

/// Core implementation for `op = 33` (`0x4aef32`: tile wall-flags lookup + rotation).
unsafe fn iso_wall_flags_rot_inner(
    base: *mut u8,
    mem_len: usize,
    this: u32,
    out_ptr: u32,
    packed_xyz: u32,
) -> bool {
    if this == 0
        || out_ptr == 0
        || !within(this, 0x88, mem_len)
        || !within(out_ptr, 4, mem_len)
    {
        return false;
    }
    let rot = read_u32_le(base, this + 0x84);
    let neg_rot = 0u32.wrapping_sub(rot) & 3;
    let z = ((packed_xyz >> 16) as u8 as i8) as i32;
    let floor_idx = z - 1;
    let slot_off = 0x68i32.wrapping_add(floor_idx.wrapping_mul(4));
    if slot_off < 0 {
        return false;
    }
    let slot_addr = this.wrapping_add(slot_off as u32);
    if !within(slot_addr, 4, mem_len) {
        return false;
    }
    let Some((rx, ry)) = rot_tile_xy_inner(
        base,
        mem_len,
        packed_xyz as u8,
        (packed_xyz >> 8) as u8,
        neg_rot,
    ) else {
        return false;
    };
    let slot_ptr = read_u32_le(base, slot_addr);
    if slot_ptr == 0 || !within(slot_ptr, 4, mem_len) {
        return false;
    }
    let arr = read_u32_le(base, slot_ptr);
    let flat_idx = (((ry as i8) as i32) << 6) + ((rx as i8) as i32);
    if arr == 0 || flat_idx < 0 {
        return false;
    }
    let elem_addr = arr.wrapping_add((flat_idx as u32).wrapping_mul(4));
    if !within(elem_addr, 4, mem_len) {
        return false;
    }
    let mut b0 = *base.add(elem_addr as usize);
    let mut b1 = *base.add(elem_addr as usize + 1);
    let mut b2 = *base.add(elem_addr as usize + 2);
    let mut b3 = *base.add(elem_addr as usize + 3);

    // Exact match of `0x4aeea6` + `0x4aefd1`.
    let count = i32::from(b0 != 0x7f) + i32::from(b2 != 0x7f);
    if rot != 0 && count != 0 {
        match rot {
            1 => {
                let (nb0, nb1) = (b1.wrapping_neg(), b0);
                b0 = nb0;
                b1 = nb1;
                if count > 1 {
                    let (nb2, nb3) = (b3.wrapping_neg(), b2);
                    b2 = nb2;
                    b3 = nb3;
                }
            }
            2 => {
                b0 = b0.wrapping_neg();
                b1 = b1.wrapping_neg();
                if count > 1 {
                    b2 = b2.wrapping_neg();
                    b3 = b3.wrapping_neg();
                }
            }
            3 => {
                let (nb0, nb1) = (b1, b0.wrapping_neg());
                b0 = nb0;
                b1 = nb1;
                if count > 1 {
                    let (nb2, nb3) = (b3, b2.wrapping_neg());
                    b2 = nb2;
                    b3 = nb3;
                }
            }
            _ => {}
        }
    }
    *base.add(out_ptr as usize) = b0;
    *base.add(out_ptr as usize + 1) = b1;
    *base.add(out_ptr as usize + 2) = b2;
    *base.add(out_ptr as usize + 3) = b3;
    true
}

/// `op = 33`: Whole-function kernel for `0x4aef32` (`IsoWallFlagsRot`).
fn iso_wall_flags_rot<H: KernelHost>(caller: &mut H) -> i32 {
    let this = get_reg(caller, ECX);
    let esp = get_reg(caller, ESP);

    let data = caller.k_mem_mut();
    let mem_len = data.len();
    if !within(esp, 12, mem_len) {
        WALL_FLAGS_FB.fetch_add(1, Ordering::Relaxed);
        return 0;
    }

    let base = data.as_mut_ptr();
    let (ret_addr, out_ptr, packed_xyz) = unsafe {
        (
            read_u32_le(base, esp),
            read_u32_le(base, esp + 4),
            read_u32_le(base, esp + 8),
        )
    };
    if unsafe { iso_wall_flags_rot_inner(base, mem_len, this, out_ptr, packed_xyz) } {
        WALL_FLAGS_OK.fetch_add(1, Ordering::Relaxed);
        set_reg(caller, EAX, out_ptr);
        set_reg(caller, ACTUAL_RETURN, ret_addr);
        set_reg(caller, ESP, esp.wrapping_add(12));
        1
    } else {
        WALL_FLAGS_FB.fetch_add(1, Ordering::Relaxed);
        0
    }
}

/// Core implementation for `op = 34` (`0x4c9e4d`: isometric screen-Y + Z-table lookup).
/// Returns `Some((screen_y, z_depth))` without mutating guest RAM until validated.
unsafe fn iso_project_screen_yz_compute(
    base: *const u8,
    mem_len: usize,
    z_obj: u32,
    draw_ctx: u32,
    base_y: i32,
    alt_raw: f32,
    floor_level: i32,
) -> Option<(i32, i32)> {
    if z_obj == 0
        || draw_ctx == 0
        || !within(z_obj, 0x94, mem_len)
        || !within(draw_ctx, 0x30, mem_len)
        || !within(0x668984, 4, mem_len)
        || !within(0x67343c, 4, mem_len)
        || !within(0x666578, 4, mem_len)
        || !within(0x6f0084, 4, mem_len)
        || !within(0x703e98, 8, mem_len)
    {
        return None;
    }
    // Require `0x434e9b` lazy-init constant (`0x703e9c`) to be initialized already.
    if (*base.add(0x703e98) & 1) == 0 {
        return None;
    }
    let rect_owner = read_u32_le(base, draw_ctx + 0x2c);
    if rect_owner == 0 || !within(rect_owner.wrapping_add(0x68), 16, mem_len) {
        return None;
    }
    let zoom = read_u32_le(base, draw_ctx + 0x20);
    if zoom > 3 {
        return None;
    }
    let edi = 3 - zoom;
    let floor_minus_1 = floor_level.wrapping_sub(1);
    let floor_y_off = (read_u32_le(base, z_obj + edi * 4 + 0x6c) as i32).wrapping_mul(floor_minus_1);
    let esi = (4i32.wrapping_shl(zoom & 31))
        .wrapping_add(floor_y_off)
        .wrapping_add(base_y);

    if !alt_raw.is_finite() {
        return None;
    }
    let c_third = read_f32_bits(base, 0x668984);
    let c_scale = read_f32_bits(base, 0x703e9c);
    let h_step1 = (f64::from(c_third) * f64::from(alt_raw)) as f32;
    let h = (f64::from(c_scale) * f64::from(h_step1)) as f32;
    if !h.is_finite() {
        return None;
    }

    // After `OffsetRect(&rect, -rect.left, -rect.top)`, `rect.top ([ebp-0x14]) == 0`.
    let min_y = 0i32.wrapping_sub(read_u32_le(base, z_obj + edi * 4 + 0x1c) as i32);
    let max_y = read_u32_le(base, z_obj + 0x28) as i32;
    if esi < min_y || esi >= max_y {
        return Some((min_y, 0));
    }

    let mut screen_y = esi.wrapping_sub(floor_y_off);
    let cam_y = read_u32_le(base, 0x6f0084) as i32;
    let z_row = esi.wrapping_sub(cam_y);
    let z_tbl = read_u32_le(base, z_obj + (7 - zoom) * 4);
    let z_addr = z_tbl.wrapping_add((z_row as u32).wrapping_mul(4));
    if z_tbl == 0 || !within(z_addr, 4, mem_len) {
        return None;
    }
    let mut z_val = (read_u32_le(base, z_addr) as i32)
        .wrapping_add((read_u32_le(base, z_obj + edi * 4 + 0x84) as i32).wrapping_mul(floor_minus_1));

    let c_eps = read_f32_bits(base, 0x67343c);
    if f64::from(alt_raw.abs()) > f64::from(c_eps) {
        let h_floor = f64::from(h).floor();
        if !h_floor.is_finite() || !(-1e7..=1e7).contains(&h_floor) {
            return None;
        }
        let idx = h_floor as i32;
        let alt_tbl = read_u32_le(base, z_obj + edi * 4 + 0x48);
        let alt_addr = alt_tbl.wrapping_add((idx as u32).wrapping_mul(2));
        if alt_tbl == 0 || !within(alt_addr, 4, mem_len) {
            return None;
        }
        let v0 = read_u16_le(base, alt_addr) as i16 as i32;
        let v1 = read_u16_le(base, alt_addr + 2) as i16 as i32;
        let c_half = f64::from(read_f32_bits(base, 0x666578));
        let dz_f = f64::from(v1.wrapping_sub(v0)) * (f64::from(h) - f64::from(idx)) + c_half;
        if !dz_f.is_finite() || !(-2.0e9..=2.0e9).contains(&dz_f) {
            return None;
        }
        z_val = z_val.wrapping_add(v0.wrapping_add(dz_f as i32));
        let scale = 1i32.wrapping_shl((zoom + 1) & 31);
        let dy_f = f64::from(scale) * f64::from(h) + c_half;
        if !dy_f.is_finite() || !(-2.0e9..=2.0e9).contains(&dy_f) {
            return None;
        }
        screen_y = screen_y.wrapping_sub(dy_f as i32);
    }
    Some((screen_y, z_val))
}

/// `op = 34`: Whole-function kernel for `0x4c9e4d` (`IsoProjectScreenYZ`).
fn iso_project_screen_yz<H: KernelHost>(caller: &mut H) -> i32 {
    let z_obj = get_reg(caller, ECX);
    let esp = get_reg(caller, ESP);

    let data = caller.k_mem_mut();
    let mem_len = data.len();
    if !within(esp, 20, mem_len) {
        PROJ_SYZ_FB.fetch_add(1, Ordering::Relaxed);
        return 0;
    }

    let base = data.as_mut_ptr();
    let (ret_addr, draw_ctx, base_y, alt_ptr, floor_level) = unsafe {
        (
            read_u32_le(base, esp),
            read_u32_le(base, esp + 4),
            read_u32_le(base, esp + 8) as i32,
            read_u32_le(base, esp + 12),
            read_u32_le(base, esp + 16) as i32,
        )
    };
    if alt_ptr == 0 || !within(alt_ptr, 4, mem_len) {
        PROJ_SYZ_FB.fetch_add(1, Ordering::Relaxed);
        return 0;
    }
    let alt_raw = unsafe { read_f32_bits(base, alt_ptr) };
    if let Some((screen_y, z_val)) = unsafe {
        iso_project_screen_yz_compute(base, mem_len, z_obj, draw_ctx, base_y, alt_raw, floor_level)
    } {
        unsafe {
            write_u32_le(base, draw_ctx + 0x24, screen_y as u32);
            write_u32_le(base, draw_ctx + 0x28, z_val as u32);
        }
        PROJ_SYZ_OK.fetch_add(1, Ordering::Relaxed);
        set_reg(caller, ACTUAL_RETURN, ret_addr);
        set_reg(caller, ESP, esp.wrapping_add(20));
        1
    } else {
        PROJ_SYZ_FB.fetch_add(1, Ordering::Relaxed);
        0
    }
}

/// Core implementation for `op = 35` (`0x4a9e60`: isometric tile-to-screen projection).
/// Returns packed `(sy as i16 as u16) | ((sx as i16 as u16) << 16)`.
#[allow(clippy::too_many_arguments)]
unsafe fn iso_tile_to_screen_compute(
    base: *const u8,
    mem_len: usize,
    this: u32,
    x_u8: u8,
    y_u8: u8,
    z_u8: u8,
    zoom_arg: i32,
    opt_alt_override: Option<u8>,
    opt_alt_ptr: u32,
) -> Option<u32> {
    if this == 0
        || !within(GLOBAL_CAM_X, 12, mem_len)
        || !within(GLOBAL_LOT_ROT_ROOT, 4, mem_len)
    {
        return None;
    }
    let x = (x_u8 as i8) as i32;
    let y = (y_u8 as i8) as i32;
    let z = (z_u8 as i8) as i32;

    let alt_u8 = if let Some(v) = opt_alt_override {
        v
    } else if opt_alt_ptr != 0 {
        if !within(opt_alt_ptr, 1, mem_len) {
            return None;
        }
        *base.add(opt_alt_ptr as usize)
    } else {
        let world = read_u32_le(base, GLOBAL_LOT_ROT_ROOT);
        if world == 0 || !within(world, 0x88, mem_len) {
            return None;
        }
        let min_x = (read_u32_le(base, world + 0x70) as i32).wrapping_add(1);
        let max_x = (read_u32_le(base, world + 0x74) as i32).wrapping_sub(1);
        let min_y = (read_u32_le(base, world + 0x78) as i32).wrapping_add(1);
        let max_y = (read_u32_le(base, world + 0x7c) as i32).wrapping_sub(1);
        if x < min_x || x > max_x || y < min_y || y > max_y {
            0
        } else {
            let quad = rot_tile_quad_inner(base, mem_len, world, x_u8, y_u8)?;
            (quad >> 8) as u8
        }
    };

    let cur_cam_x = read_u32_le(base, GLOBAL_CAM_X) as i32;
    let cur_cam_y = read_u32_le(base, GLOBAL_CAM_Y) as i32;
    let cur_zoom = read_u32_le(base, GLOBAL_ZOOM) as i32;
    let (cam_x, cam_y, zoom) = if zoom_arg == cur_zoom {
        (cur_cam_x, cur_cam_y, cur_zoom)
    } else {
        let diff = cur_zoom.wrapping_sub(zoom_arg);
        if diff > 0 {
            if diff >= 31 {
                return None;
            }
            let div = 1i32 << (diff as u32);
            (cur_cam_x / div, cur_cam_y / div, zoom_arg)
        } else {
            let shift = (0i32.wrapping_sub(diff)) as u32 & 31;
            let mul = 1i32.wrapping_shl(shift);
            (cur_cam_x.wrapping_mul(mul), cur_cam_y.wrapping_mul(mul), zoom_arg)
        }
    };

    // Exact match of `0x4b3e97` + altitude shift at `0x4a9f73..0x4a9fab`.
    let floor_idx = 0x4cu32.wrapping_sub(zoom as u32);
    let floor_addr = this.wrapping_add(floor_idx.wrapping_mul(4));
    if !within(floor_addr, 4, mem_len) {
        return None;
    }
    let floor_h = read_u32_le(base, floor_addr) as i32;
    let z_shift = (zoom as u32) & 31;
    let sx = x
        .wrapping_sub(y)
        .wrapping_mul(8i32.wrapping_shl(z_shift))
        .wrapping_add(cam_x);
    let mut sy = x
        .wrapping_add(y)
        .wrapping_mul(4i32.wrapping_shl(z_shift))
        .wrapping_add(cam_y)
        .wrapping_sub(floor_h.wrapping_mul(z - 1));
    sy = sy.wrapping_sub((u32::from(alt_u8).wrapping_shl((zoom.wrapping_add(1)) as u32 & 31)) as i32);

    let lo = (sy as i16) as u16 as u32;
    let hi = (sx as i16) as u16 as u32;
    Some(lo | (hi << 16))
}

/// `op = 35`: Whole-function kernel for `0x4a9e60` (`IsoTileToScreen`).
fn iso_tile_to_screen<H: KernelHost>(caller: &mut H) -> i32 {
    let this = get_reg(caller, ECX);
    let esp = get_reg(caller, ESP);

    let data = caller.k_mem_mut();
    let mem_len = data.len();
    if !within(esp, 28, mem_len) {
        TILE_SCR_FB.fetch_add(1, Ordering::Relaxed);
        return 0;
    }

    let base = data.as_mut_ptr();
    let (ret_addr, out_ptr, x_arg, y_arg, z_arg, zoom_arg, opt_alt_ptr) = unsafe {
        (
            read_u32_le(base, esp),
            read_u32_le(base, esp + 4),
            read_u32_le(base, esp + 8) as u8,
            read_u32_le(base, esp + 12) as u8,
            read_u32_le(base, esp + 16) as u8,
            read_u32_le(base, esp + 20) as i32,
            read_u32_le(base, esp + 24),
        )
    };
    if out_ptr == 0 || !within(out_ptr, 4, mem_len) {
        TILE_SCR_FB.fetch_add(1, Ordering::Relaxed);
        return 0;
    }

    if let Some(packed) = unsafe {
        iso_tile_to_screen_compute(
            base,
            mem_len,
            this,
            x_arg,
            y_arg,
            z_arg,
            zoom_arg,
            None,
            opt_alt_ptr,
        )
    } {
        unsafe { write_u32_le(base, out_ptr, packed) };
        TILE_SCR_OK.fetch_add(1, Ordering::Relaxed);
        set_reg(caller, EAX, out_ptr);
        set_reg(caller, ACTUAL_RETURN, ret_addr);
        set_reg(caller, ESP, esp.wrapping_add(28));
        1
    } else {
        TILE_SCR_FB.fetch_add(1, Ordering::Relaxed);
        0
    }
}

/// Core implementation for `op = 36` (`0x4a9fd7`: isometric subtile-to-screen projection).
#[allow(clippy::too_many_arguments)]
unsafe fn iso_subtile_to_screen_compute(
    base: *const u8,
    mem_len: usize,
    this: u32,
    sub_y: i32,
    sub_x: i32,
    z_u8: u8,
    zoom_arg: i32,
    opt_alt_override: Option<u8>,
    opt_alt_ptr: u32,
) -> Option<u32> {
    if this == 0 || !within(this, 0x60, mem_len) {
        return None;
    }
    let tx = ((sub_x >> 4) as i16) as i32;
    let fx = sub_x & 0x0f;
    let ty = ((sub_y >> 4) as i16) as i32;
    let fy = sub_y & 0x0f;

    let pt = iso_tile_to_screen_compute(
        base,
        mem_len,
        this,
        tx as u8,
        ty as u8,
        z_u8,
        zoom_arg,
        opt_alt_override,
        opt_alt_ptr,
    )?;

    let (h0, h1, h2, h3) = if let Some(a) = opt_alt_override {
        (a, a, a, a)
    } else if opt_alt_ptr != 0 {
        if !within(opt_alt_ptr, 1, mem_len) {
            return None;
        }
        let a = *base.add(opt_alt_ptr as usize);
        (a, a, a, a)
    } else {
        let world = read_u32_le(base, GLOBAL_LOT_ROT_ROOT);
        if world == 0 || !within(world, 0x88, mem_len) {
            return None;
        }
        let tx_s = (tx as u8 as i8) as i32;
        let ty_s = (ty as u8 as i8) as i32;
        let min_x = (read_u32_le(base, world + 0x70) as i32).wrapping_add(1);
        let max_x = (read_u32_le(base, world + 0x74) as i32).wrapping_sub(1);
        let min_y = (read_u32_le(base, world + 0x78) as i32).wrapping_add(1);
        let max_y = (read_u32_le(base, world + 0x7c) as i32).wrapping_sub(1);
        if tx_s < min_x || tx_s > max_x || ty_s < min_y || ty_s > max_y {
            (0, 0, 0, 0)
        } else {
            let quad = rot_tile_quad_inner(base, mem_len, world, tx as u8, ty as u8)?;
            (
                quad as u8,
                (quad >> 8) as u8,
                (quad >> 16) as u8,
                (quad >> 24) as u8,
            )
        }
    };

    let mut pt_y = pt as i16;
    let mut pt_x = (pt >> 16) as i16;
    let shift = (zoom_arg.wrapping_add(1)) as u32 & 31;
    let half_w = read_u32_le(base, this + 0x5c) as i32;

    if fx == fy {
        let dy = ((i32::from(h1) - i32::from(h3) + 4).wrapping_shl(shift)).wrapping_mul(fx) / 16;
        pt_y = pt_y.wrapping_add(dy as i16);
    } else if fx > fy {
        let v1 = ((i32::from(h1) - i32::from(h2) + 2).wrapping_shl(shift)).wrapping_mul(fx) / 16;
        let sx_part = half_w.wrapping_mul(fx) / 16;
        let v2 = ((i32::from(h1) - i32::from(h3) + 4).wrapping_shl(shift)).wrapping_mul(fx) / 16;
        let dy = v1.wrapping_add(v2.wrapping_sub(v1).wrapping_mul(fy) / fx);
        let dx = sx_part.wrapping_sub(sx_part.wrapping_mul(fy) / fx);
        pt_y = pt_y.wrapping_add(dy as i16);
        pt_x = pt_x.wrapping_add(dx as i16);
    } else {
        let v1 = ((i32::from(h1) - i32::from(h0) + 2).wrapping_shl(shift)).wrapping_mul(fy) / 16;
        let sx_part = half_w.wrapping_mul(fy) / (-16);
        let v2 = ((i32::from(h1) - i32::from(h3) + 4).wrapping_shl(shift)).wrapping_mul(fy) / 16;
        let dy = v1.wrapping_add(v2.wrapping_sub(v1).wrapping_mul(fx) / fy);
        let dx = sx_part.wrapping_sub(sx_part.wrapping_mul(fx) / fy);
        pt_y = pt_y.wrapping_add(dy as i16);
        pt_x = pt_x.wrapping_add(dx as i16);
    }

    Some((pt_y as u16 as u32) | ((pt_x as u16 as u32) << 16))
}

/// `op = 36`: Whole-function kernel for `0x4a9fd7` (`IsoSubtileToScreen`).
fn iso_subtile_to_screen<H: KernelHost>(caller: &mut H) -> i32 {
    let this = get_reg(caller, ECX);
    let esp = get_reg(caller, ESP);

    let data = caller.k_mem_mut();
    let mem_len = data.len();
    if !within(esp, 28, mem_len) {
        SUBTILE_SCR_FB.fetch_add(1, Ordering::Relaxed);
        return 0;
    }

    let base = data.as_mut_ptr();
    let (ret_addr, out_ptr, sub_y, sub_x, z_arg, zoom_arg, opt_alt_ptr) = unsafe {
        (
            read_u32_le(base, esp),
            read_u32_le(base, esp + 4),
            read_u32_le(base, esp + 8) as i32,
            read_u32_le(base, esp + 12) as i32,
            read_u32_le(base, esp + 16) as u8,
            read_u32_le(base, esp + 20) as i32,
            read_u32_le(base, esp + 24),
        )
    };
    if out_ptr == 0 || !within(out_ptr, 4, mem_len) {
        SUBTILE_SCR_FB.fetch_add(1, Ordering::Relaxed);
        return 0;
    }

    if let Some(packed) = unsafe {
        iso_subtile_to_screen_compute(
            base,
            mem_len,
            this,
            sub_y,
            sub_x,
            z_arg,
            zoom_arg,
            None,
            opt_alt_ptr,
        )
    } {
        unsafe { write_u32_le(base, out_ptr, packed) };
        SUBTILE_SCR_OK.fetch_add(1, Ordering::Relaxed);
        set_reg(caller, EAX, out_ptr);
        set_reg(caller, ACTUAL_RETURN, ret_addr);
        set_reg(caller, ESP, esp.wrapping_add(28));
        1
    } else {
        SUBTILE_SCR_FB.fetch_add(1, Ordering::Relaxed);
        0
    }
}

/// `op = 37`: Mid-function block-jump kernel `0x59a2f5 -> 0x59a3a4` inside `0x59a1ce`.
/// Fuses 8-corner AABB expansion + PACODE setters + `0x5a8130(6, 8, ...)` (`0x665290` 3x3 transform)
/// + `0x5c74c0` (`VertexAabb`) into a single native call with exact PACODE global updates.
fn aabb_8corner_project<H: KernelHost>(caller: &mut H) -> i32 {
    let ebp = get_reg(caller, EBP);

    let data = caller.k_mem_mut();
    let mem_len = data.len();
    if ebp < 0x150
        || !within(ebp - 0x14c, 0x14c, mem_len)
        || !within(0x6d2008, 0x30, mem_len)
        || !within(0x6d21bc, 0x1c, mem_len)
        || !within(0x6f76bc, 0x58, mem_len)
    {
        AABB8_FB.fetch_add(1, Ordering::Relaxed);
        return 0;
    }

    let base = data.as_mut_ptr();
    let ok = unsafe {
        // Only accelerate the standard PACODE path (`0x665290 -> 0x665540`).
        // If `0x6d2008` is already cached at mode `6`, also verify cached dispatch state matches.
        let cur_mode = read_u32_le(base, 0x6d2008);
        if *base.add(0x6d21d4) != 0
            || *base.add(0x6d21bc) != 0
            || read_u32_le(base, 0x6d2030) != 0x665290
            || (cur_mode == 6
                && (read_u32_le(base, 0x6f76cc) != 0x665290
                    || read_u32_le(base, 0x6f76bc) != 0
                    || read_u32_le(base, 0x6f76f0) != 0))
        {
            false
        } else {
            let box_ptr = read_u32_le(base, ebp - 0x24);
            let mat_ptr = read_u32_le(base, ebp - 0x28);
            let trans_ptr = read_u32_le(base, ebp - 0x30);
            let start_idx = read_u32_le(base, ebp - 0x20);
            let aabb_ptr = ebp - 0x68;
            let src_buf = ebp - 0xec;
            let dst_buf = ebp - 0x14c;

            if box_ptr == 0
                || mat_ptr == 0
                || trans_ptr == 0
                || !within(box_ptr, 24, mem_len)
                || !within(mat_ptr, 36, mem_len)
                || !within(trans_ptr, 12, mem_len)
                || !disjoint(box_ptr, 24, dst_buf, 0x14c)
                || !disjoint(mat_ptr, 36, dst_buf, 0x14c)
                || !disjoint(trans_ptr, 12, dst_buf, 0x14c)
            {
                false
            } else {
                let b = [
                    read_f32_bits(base, box_ptr),
                    read_f32_bits(base, box_ptr + 4),
                    read_f32_bits(base, box_ptr + 8),
                    read_f32_bits(base, box_ptr + 12),
                    read_f32_bits(base, box_ptr + 16),
                    read_f32_bits(base, box_ptr + 20),
                ];
                let m = [
                    f64::from(read_f32_bits(base, mat_ptr)),
                    f64::from(read_f32_bits(base, mat_ptr + 4)),
                    f64::from(read_f32_bits(base, mat_ptr + 8)),
                    f64::from(read_f32_bits(base, mat_ptr + 12)),
                    f64::from(read_f32_bits(base, mat_ptr + 16)),
                    f64::from(read_f32_bits(base, mat_ptr + 20)),
                    f64::from(read_f32_bits(base, mat_ptr + 24)),
                    f64::from(read_f32_bits(base, mat_ptr + 28)),
                    f64::from(read_f32_bits(base, mat_ptr + 32)),
                ];
                let t = [
                    f64::from(read_f32_bits(base, trans_ptr)),
                    f64::from(read_f32_bits(base, trans_ptr + 4)),
                    f64::from(read_f32_bits(base, trans_ptr + 8)),
                ];
                let mut cur_min_x = read_f32_bits(base, aabb_ptr);
                let mut cur_min_y = read_f32_bits(base, aabb_ptr + 4);
                let mut cur_min_z = read_f32_bits(base, aabb_ptr + 8);
                let mut cur_max_x = read_f32_bits(base, aabb_ptr + 12);
                let mut cur_max_y = read_f32_bits(base, aabb_ptr + 16);
                let mut cur_max_z = read_f32_bits(base, aabb_ptr + 20);

                let all_valid = b.iter().all(|v| v.is_finite())
                    && m.iter().all(|v| v.is_finite())
                    && t.iter().all(|v| v.is_finite())
                    && cur_min_x.is_finite()
                    && cur_min_y.is_finite()
                    && cur_min_z.is_finite()
                    && cur_max_x.is_finite()
                    && cur_max_y.is_finite()
                    && cur_max_z.is_finite();
                if !all_valid {
                    false
                } else {
                    let mut out_pts = [[0.0f32; 3]; 8];
                    let mut in_pts = [[0.0f32; 3]; 8];
                    let mut nan_out = false;
                    for i in 0..8u32 {
                        let k = start_idx.wrapping_add(i);
                        let cx = b[((k & 1) * 3) as usize];
                        let cy = b[(((k >> 1) & 1) * 3 + 1) as usize];
                        let cz = b[(((k >> 2) & 1) * 3 + 2) as usize];
                        in_pts[i as usize] = [cx, cy, cz];

                        let x = f64::from(cx);
                        let y = f64::from(cy);
                        let z = f64::from(cz);
                        let ox = (x * m[0] + y * m[3] + z * m[6] + t[0]) as f32;
                        let oy = (x * m[1] + y * m[4] + z * m[7] + t[1]) as f32;
                        let oz = (x * m[2] + y * m[5] + z * m[8] + t[2]) as f32;
                        if ox.is_nan() || oy.is_nan() || oz.is_nan() {
                            nan_out = true;
                            break;
                        }
                        out_pts[i as usize] = [ox, oy, oz];
                        if ox < cur_min_x {
                            cur_min_x = ox;
                        }
                        if oy < cur_min_y {
                            cur_min_y = oy;
                        }
                        if oz < cur_min_z {
                            cur_min_z = oz;
                        }
                        if ox > cur_max_x {
                            cur_max_x = ox;
                        }
                        if oy > cur_max_y {
                            cur_max_y = oy;
                        }
                        if oz > cur_max_z {
                            cur_max_z = oz;
                        }
                    }

                    if nan_out {
                        false
                    } else {
                        // Commit stack temporaries, AABB, and exact PACODE global state.
                        *base.add((ebp - 0x04) as usize) = 1;
                        write_u32_le(base, ebp - 0x20, start_idx.wrapping_add(8));
                        write_u32_le(base, ebp - 0x10, 0);
                        for (i, p) in in_pts.iter().enumerate() {
                            let off = src_buf + (i as u32) * 12;
                            write_f32_bits(base, off, p[0]);
                            write_f32_bits(base, off + 4, p[1]);
                            write_f32_bits(base, off + 8, p[2]);
                        }
                        for (i, p) in out_pts.iter().enumerate() {
                            let off = dst_buf + (i as u32) * 12;
                            write_f32_bits(base, off, p[0]);
                            write_f32_bits(base, off + 4, p[1]);
                            write_f32_bits(base, off + 8, p[2]);
                        }
                        write_f32_bits(base, aabb_ptr, cur_min_x);
                        write_f32_bits(base, aabb_ptr + 4, cur_min_y);
                        write_f32_bits(base, aabb_ptr + 8, cur_min_z);
                        write_f32_bits(base, aabb_ptr + 12, cur_max_x);
                        write_f32_bits(base, aabb_ptr + 16, cur_max_y);
                        write_f32_bits(base, aabb_ptr + 20, cur_max_z);

                        // Mirror PACODE globals updated by `0x5a6f40/60/ef0/ec0` + `0x5a8130(6, ...)`.
                        write_u32_le(base, 0x6d200c, 12);
                        write_u32_le(base, 0x6d2010, 12);
                        write_u32_le(base, 0x6f76e8, mat_ptr);
                        write_u32_le(base, 0x6f770c, 1);
                        write_u32_le(base, 0x6f76e4, trans_ptr);
                        write_u32_le(base, 0x6f7708, 1);
                        write_u32_le(base, 0x6f76f0, 0);
                        write_u32_le(base, 0x6d2008, 6);
                        write_u32_le(base, 0x6f76cc, 0x665290);
                        write_u32_le(base, 0x6f76bc, 0);
                        let p0 = read_u32_le(base, 0x6f7700);
                        let p4 = read_u32_le(base, 0x6f7704);
                        write_u32_le(base, 0x6f76d0, p0);
                        write_u32_le(base, 0x6f76d4, p4);
                        write_u32_le(base, 0x6f76d8, src_buf);
                        write_u32_le(base, 0x6f76c8, dst_buf);
                        true
                    }
                }
            }
        }
    };

    if ok {
        AABB8_OK.fetch_add(1, Ordering::Relaxed);
        1
    } else {
        AABB8_FB.fetch_add(1, Ordering::Relaxed);
        0
    }
}

/// Core atomic implementation for `op = 38` (`0x4b99c2`: project isometric position into DrawContext).
/// Validates everything (including vtable target `0x4a9fd7` and `0x4c9e4d`) before mutating guest RAM.
unsafe fn iso_project_to_draw_ctx_inner(
    base: *mut u8,
    mem_len: usize,
    pos_obj: u32,
    draw_ctx: u32,
) -> bool {
    if pos_obj == 0
        || draw_ctx == 0
        || !within(pos_obj, 0x18, mem_len)
        || !within(draw_ctx, 0x68, mem_len)
        || !within(0x666578, 4, mem_len)
        || !within(0x66881c, 4, mem_len)
        || !within(0x703e88, 8, mem_len)
    {
        return false;
    }
    // Require `0x454f69` lazy constant (`0x703e8c`) to be initialized already.
    if (*base.add(0x703e88) & 1) == 0 {
        return false;
    }

    let c_half = f64::from(read_f32_bits(base, 0x666578));
    let px_f = f64::from(read_f32_bits(base, pos_obj)) + c_half;
    let py_f = f64::from(read_f32_bits(base, pos_obj + 4)) + c_half;
    let pz_raw = read_f32_bits(base, pos_obj + 8);
    if !px_f.is_finite()
        || !py_f.is_finite()
        || !pz_raw.is_finite()
        || !(-2.0e9..=2.0e9).contains(&px_f)
        || !(-2.0e9..=2.0e9).contains(&py_f)
    {
        return false;
    }
    let mut sub_x = px_f as i32;
    let mut sub_y = py_f as i32;

    let mut floor_val = read_u32_le(base, pos_obj + 0x0c) as i32;
    // `0x4b462b(draw_ctx, 3, 1)` computes `neg; sbb; inc`, returning 1 iff bit 0 of `[draw_ctx+0x64]` is CLEAR!
    let flag_3_1_clear = (read_u32_le(base, draw_ctx + 0x64) & 1) == 0;
    let zoom = read_u32_le(base, draw_ctx + 0x20) as i32;

    let (new_sx, new_sy) = if flag_3_1_clear {
        if !within(GLOBAL_LOT_ROT_ROOT, 4, mem_len) {
            return false;
        }
        let world = read_u32_le(base, GLOBAL_LOT_ROT_ROOT);
        if world == 0 || !within(world, 0x88, mem_len) {
            return false;
        }
        let rot = read_u32_le(base, world + 0x84);
        // Exact `0x47bd91(&sub_x, &sub_y, rot, 0x401)` (limit = 0x400).
        match rot {
            1 => {
                let old_x = sub_x;
                sub_x = 0x400i32.wrapping_sub(sub_y);
                sub_y = old_x;
            }
            2 => {
                sub_x = 0x400i32.wrapping_sub(sub_x);
                sub_y = 0x400i32.wrapping_sub(sub_y);
            }
            3 => {
                let old_y = sub_y;
                sub_y = 0x400i32.wrapping_sub(sub_x);
                sub_x = old_y;
            }
            _ => {}
        }
        let pz_round = f64::from(pz_raw) + c_half;
        if !pz_round.is_finite() || !(-2.0e9..=2.0e9).contains(&pz_round) {
            return false;
        }
        let alt_u8 = (pz_round as i32) as u8;
        let viewer = read_u32_le(base, draw_ctx + 0x18);
        if viewer == 0 || !within(viewer, 4, mem_len) {
            return false;
        }
        let vtbl = read_u32_le(base, viewer);
        if vtbl == 0 || !within(vtbl, 4, mem_len) || read_u32_le(base, vtbl) != 0x4a9fd7 {
            // Unknown virtual override: fall back safely to guest Wasm.
            return false;
        }
        let Some(packed) = iso_subtile_to_screen_compute(
            base,
            mem_len,
            viewer,
            sub_y,
            sub_x,
            floor_val as u8,
            zoom,
            Some(alt_u8),
            0,
        ) else {
            return false;
        };
        (((packed >> 16) as i16) as i32, (packed as i16) as i32)
    } else {
        let a_x = ((read_u32_le(base, draw_ctx + 0x54) as i32 >> 4) as i8) as i32;
        let a_y = ((read_u32_le(base, draw_ctx + 0x50) as i32 >> 4) as i8) as i32;
        let b_x = ((sub_x >> 4) as i8) as i32;
        let b_y = ((sub_y >> 4) as i8) as i32;
        let z_shift = (zoom as u32) & 31;
        let dx = (b_x - a_x - b_y + a_y).wrapping_mul(8i32.wrapping_shl(z_shift));
        let dy = (b_x - a_x - a_y + b_y).wrapping_mul(4i32.wrapping_shl(z_shift));
        let old_sx = read_u32_le(base, pos_obj + 0x10) as i32;
        let old_sy = read_u32_le(base, pos_obj + 0x14) as i32;
        (old_sx.wrapping_add(dx), old_sy.wrapping_add(dy))
    };

    if floor_val == 0 {
        floor_val = 1;
    }
    let c_454 = f64::from(read_f32_bits(base, 0x703e8c));
    let c_three = f64::from(read_f32_bits(base, 0x66881c));
    let scaled_z = (c_454 * f64::from(pz_raw) * c_three) as f32;
    if !scaled_z.is_finite() {
        return false;
    }

    let z_shift = (zoom as u32) & 31;
    let alt_scale = 1i32.wrapping_shl((zoom.wrapping_add(1)) as u32 & 31);
    let alt_px_f = f64::from(alt_scale) * f64::from(pz_raw) + c_half;
    if !alt_px_f.is_finite() || !(-2.0e9..=2.0e9).contains(&alt_px_f) {
        return false;
    }
    let base_y = (alt_px_f as i32)
        .wrapping_sub(4i32.wrapping_shl(z_shift))
        .wrapping_add(new_sy);

    let z_obj = read_u32_le(base, draw_ctx + 0x44);
    let Some((screen_y, z_depth)) =
        iso_project_screen_yz_compute(base, mem_len, z_obj, draw_ctx, base_y, scaled_z, floor_val)
    else {
        return false;
    };

    // Commit atomically after all guards have succeeded.
    write_u32_le(base, pos_obj + 0x0c, floor_val as u32);
    write_u32_le(base, pos_obj + 0x10, new_sx as u32);
    write_u32_le(base, pos_obj + 0x14, new_sy as u32);
    write_u32_le(base, draw_ctx + 0x24, screen_y as u32);
    write_u32_le(base, draw_ctx + 0x28, z_depth as u32);
    true
}

/// `op = 38`: Whole-function kernel for `0x4b99c2` (`IsoProjectToDrawCtx`).
fn iso_project_to_draw_ctx<H: KernelHost>(caller: &mut H) -> i32 {
    let pos_obj = get_reg(caller, ECX);
    let esp = get_reg(caller, ESP);

    let data = caller.k_mem_mut();
    let mem_len = data.len();
    if !within(esp, 8, mem_len) {
        PROJ_CTX_FB.fetch_add(1, Ordering::Relaxed);
        return 0;
    }

    let base = data.as_mut_ptr();
    let (ret_addr, draw_ctx) = unsafe { (read_u32_le(base, esp), read_u32_le(base, esp + 4)) };
    if unsafe { iso_project_to_draw_ctx_inner(base, mem_len, pos_obj, draw_ctx) } {
        PROJ_CTX_OK.fetch_add(1, Ordering::Relaxed);
        set_reg(caller, ACTUAL_RETURN, ret_addr);
        set_reg(caller, ESP, esp.wrapping_add(8));
        1
    } else {
        PROJ_CTX_FB.fetch_add(1, Ordering::Relaxed);
        0
    }
}

/// Pure helper mirroring `0x478f70` (bilinear terrain altitude lookup at subtile coord).
unsafe fn terrain_altitude_at_coord(
    base: *const u8,
    mem_len: usize,
    lot_root: u32,
    coord_ptr: u32,
) -> Option<f32> {
    if lot_root == 0
        || coord_ptr == 0
        || !within(lot_root, 0x18, mem_len)
        || !within(coord_ptr, 8, mem_len)
        || !within(0x667278, 4, mem_len)
    {
        return None;
    }
    let cy = read_u32_le(base, coord_ptr) as i32;
    let cx = read_u32_le(base, coord_ptr + 4) as i32;
    let tx = ((cx >> 4) as i16 as i8) as i32;
    let ty = ((cy >> 4) as i16 as i8) as i32;
    if tx < 0 || ty < 0 {
        return None;
    }
    let grid = read_u32_le(base, lot_root + 0x14);
    if grid == 0 || !within(grid, 0x10, mem_len) {
        return None;
    }
    let rows = read_u32_le(base, grid + 0x0c);
    let row_slot = rows.wrapping_add((tx as u32).wrapping_mul(4));
    if rows == 0 || !within(row_slot, 4, mem_len) {
        return None;
    }
    let row_ptr = read_u32_le(base, row_slot);
    let quad_addr = row_ptr.wrapping_add((ty as u32).wrapping_mul(4));
    if row_ptr == 0 || !within(quad_addr, 4, mem_len) {
        return None;
    }
    let b0 = i32::from(*base.add(quad_addr as usize));
    let b1 = i32::from(*base.add(quad_addr as usize + 1));
    let b2 = i32::from(*base.add(quad_addr as usize + 2));
    let b3 = i32::from(*base.add(quad_addr as usize + 3));

    let fx = (cx & 0x0f) as f32;
    let fy = (cy & 0x0f) as f32;
    let c_16th = f64::from(read_f32_bits(base, 0x667278));
    let h_base = f64::from(b1);
    let res = if fx == fy {
        h_base + f64::from(b3 - b1) * f64::from(fx) * c_16th
    } else if fx > fy {
        let t1 = f64::from(b2 - b1) * f64::from(fx) * c_16th;
        let t2 = f64::from(b3 - b1) * f64::from(fx) * c_16th;
        ((t2 - t1) * f64::from(fy) / f64::from(fx)) + t1 + h_base
    } else {
        let t1 = f64::from(b0 - b1) * f64::from(fy) * c_16th;
        let t2 = f64::from(b3 - b1) * f64::from(fy) * c_16th;
        ((t2 - t1) * f64::from(fx) / f64::from(fy)) + t1 + h_base
    };
    Some(res as f32)
}

/// `op = 39`: Whole-function kernel for `0x4b97eb` (`IsoPosSetupAndProject`).
fn iso_pos_setup_and_project<H: KernelHost>(caller: &mut H) -> i32 {
    let pos_obj = get_reg(caller, ECX);
    let esp = get_reg(caller, ESP);

    let data = caller.k_mem_mut();
    let mem_len = data.len();
    if pos_obj == 0
        || !within(esp, 20, mem_len)
        || !within(pos_obj, 0x18, mem_len)
        || !within(0x6e54dc, 4, mem_len)
    {
        POS_PROJ_FB.fetch_add(1, Ordering::Relaxed);
        return 0;
    }

    let base = data.as_mut_ptr();
    let (ret_addr, coord_ptr, floor_arg, draw_ctx, opt_alt) = unsafe {
        (
            read_u32_le(base, esp),
            read_u32_le(base, esp + 4),
            read_u32_le(base, esp + 8),
            read_u32_le(base, esp + 12),
            read_u32_le(base, esp + 16) as i32,
        )
    };
    if coord_ptr == 0
        || draw_ctx == 0
        || !within(coord_ptr, 8, mem_len)
        || !within(draw_ctx, 0x68, mem_len)
        || !disjoint(coord_ptr, 8, pos_obj, 0x18)
    {
        POS_PROJ_FB.fetch_add(1, Ordering::Relaxed);
        return 0;
    }

    let ok = unsafe {
        let fx = (read_u32_le(base, coord_ptr + 4) as i32) as f32;
        let fy = (read_u32_le(base, coord_ptr) as i32) as f32;
        // `0x4b462b(draw_ctx, 3, 1)` returns 1 iff bit 0 of `[draw_ctx+0x64]` is CLEAR.
        let flag_3_1_clear = (read_u32_le(base, draw_ctx + 0x64) & 1) == 0;
        let fz = if !flag_3_1_clear {
            0.0f32
        } else if opt_alt != -1 {
            opt_alt as f32
        } else {
            let lot_root = read_u32_le(base, 0x6e54dc);
            let Some(alt) = terrain_altitude_at_coord(base, mem_len, lot_root, coord_ptr) else {
                POS_PROJ_FB.fetch_add(1, Ordering::Relaxed);
                return 0;
            };
            alt
        };

        // Save `pos_obj[0..16]` so any failure in `0x4b99c2` restores guest RAM untouched.
        let saved = [
            read_u32_le(base, pos_obj),
            read_u32_le(base, pos_obj + 4),
            read_u32_le(base, pos_obj + 8),
            read_u32_le(base, pos_obj + 12),
        ];
        write_f32_bits(base, pos_obj, fx);
        write_f32_bits(base, pos_obj + 4, fy);
        write_f32_bits(base, pos_obj + 8, fz);
        write_u32_le(base, pos_obj + 12, floor_arg);

        if iso_project_to_draw_ctx_inner(base, mem_len, pos_obj, draw_ctx) {
            true
        } else {
            write_u32_le(base, pos_obj, saved[0]);
            write_u32_le(base, pos_obj + 4, saved[1]);
            write_u32_le(base, pos_obj + 8, saved[2]);
            write_u32_le(base, pos_obj + 12, saved[3]);
            false
        }
    };

    if ok {
        POS_PROJ_OK.fetch_add(1, Ordering::Relaxed);
        set_reg(caller, ACTUAL_RETURN, ret_addr);
        set_reg(caller, ESP, esp.wrapping_add(20));
        1
    } else {
        POS_PROJ_FB.fetch_add(1, Ordering::Relaxed);
        0
    }
}

/// `op = 40`: Whole-function fast-path kernel for `0x46755a` (`IsoFloorLightLookup`).
/// Handles the common non-`0xfffb` tile path directly, pushing `u8_light * f32[0x667664]` onto
/// x87 `st(0)` (`teb_base + 0x400 + ((fp_top - 1) & 7) * 8`) and falling back to guest Wasm
/// for rare `0xfffb` special/stair/sloped tiles.
fn iso_floor_light_lookup<H: KernelHost>(caller: &mut H) -> i32 {
    let this = get_reg(caller, ECX);
    let esp = get_reg(caller, ESP);
    let fp_top = get_reg(caller, FP_TOP);
    let teb_base = get_reg(caller, TEB_BASE);

    let data = caller.k_mem_mut();
    let mem_len = data.len();
    if this == 0
        || !within(esp, 12, mem_len)
        || !within(GLOBAL_LOT_ROT_ROOT, 4, mem_len)
        || !within(0x6e54dc, 4, mem_len)
        || !within(0x667664, 4, mem_len)
    {
        FLOOR_LIGHT_FB.fetch_add(1, Ordering::Relaxed);
        return 0;
    }

    let base = data.as_mut_ptr();
    let (ret_addr, coord_ptr, floor_arg) = unsafe {
        (
            read_u32_le(base, esp),
            read_u32_le(base, esp + 4),
            read_u32_le(base, esp + 8) as i32,
        )
    };
    let new_top = fp_top.wrapping_add(7) & 7;
    let st0_addr = teb_base.wrapping_add(0x400).wrapping_add(new_top * 8);
    if coord_ptr == 0 || !within(coord_ptr, 8, mem_len) || !within(st0_addr, 8, mem_len) {
        FLOOR_LIGHT_FB.fetch_add(1, Ordering::Relaxed);
        return 0;
    }

    let val_opt: Option<f64> = unsafe {
        let world = read_u32_le(base, GLOBAL_LOT_ROT_ROOT);
        let lot_root = read_u32_le(base, 0x6e54dc);
        if world == 0
            || lot_root == 0
            || !within(world, 0x88, mem_len)
            || !(0..=16).contains(&floor_arg)
        {
            None
        } else {
            let rot = read_u32_le(base, world + 0x84);
            let neg_rot = 0u32.wrapping_sub(rot) & 3;
            let raw_x = ((read_u32_le(base, coord_ptr + 4) as i32) >> 4) as u8;
            let raw_y = ((read_u32_le(base, coord_ptr) as i32) >> 4) as u8;
            let (rx, ry) = match rot_tile_xy_inner(base, mem_len, raw_x, raw_y, neg_rot) {
                Some(p) => p,
                None => return {
                    FLOOR_LIGHT_FB.fetch_add(1, Ordering::Relaxed);
                    0
                },
            };
            let rxi = (rx as i8) as i32;
            let ryi = (ry as i8) as i32;
            let z_i8 = (floor_arg as u8 as i8) as i32;
            if rxi < 0 || ryi < 0 || z_i8 < 0 {
                None
            } else {
                let t_grid_slot = lot_root.wrapping_add(0x28 + (z_i8 as u32) * 4);
                let l_grid_slot = this.wrapping_add(0x40 + (floor_arg as u32) * 4);
                if !within(t_grid_slot, 4, mem_len) || !within(l_grid_slot, 4, mem_len) {
                    None
                } else {
                    let t_grid = read_u32_le(base, t_grid_slot);
                    let l_grid = read_u32_le(base, l_grid_slot);
                    if t_grid == 0
                        || l_grid == 0
                        || !within(t_grid, 0x10, mem_len)
                        || !within(l_grid, 0x10, mem_len)
                    {
                        None
                    } else {
                        let t_rows = read_u32_le(base, t_grid + 0x0c);
                        let l_rows = read_u32_le(base, l_grid + 0x0c);
                        let t_row_slot = t_rows.wrapping_add((rxi as u32) * 4);
                        let l_row_slot = l_rows.wrapping_add((rxi as u32) * 4);
                        if t_rows == 0
                            || l_rows == 0
                            || !within(t_row_slot, 4, mem_len)
                            || !within(l_row_slot, 4, mem_len)
                        {
                            None
                        } else {
                            let t_row = read_u32_le(base, t_row_slot);
                            let l_row = read_u32_le(base, l_row_slot);
                            let t_addr = t_row.wrapping_add((ryi as u32) * 2);
                            let l_addr = l_row.wrapping_add(ryi as u32);
                            if t_row == 0
                                || l_row == 0
                                || !within(t_addr, 2, mem_len)
                                || !within(l_addr, 1, mem_len)
                            {
                                None
                            } else if read_u16_le(base, t_addr) == 0xfffb {
                                // Rare sloped/stair/special tile: fall back to full guest Wasm path.
                                None
                            } else {
                                let raw_light = u32::from(*base.add(l_addr as usize));
                                let scale = f64::from(read_f32_bits(base, 0x667664));
                                Some(f64::from(raw_light) * scale)
                            }
                        }
                    }
                }
            }
        }
    };

    if let Some(val) = val_opt {
        let bytes = val.to_le_bytes();
        unsafe {
            std::ptr::copy_nonoverlapping(bytes.as_ptr(), base.add(st0_addr as usize), 8);
        }
        FLOOR_LIGHT_OK.fetch_add(1, Ordering::Relaxed);
        set_reg(caller, FP_TOP, new_top);
        set_reg(caller, ACTUAL_RETURN, ret_addr);
        set_reg(caller, ESP, esp.wrapping_add(12));
        1
    } else {
        FLOOR_LIGHT_FB.fetch_add(1, Ordering::Relaxed);
        0
    }
}

// ============================================================================
// M3.15 E2.2 + E2.3 + Cold-Boot LUT Init Kernels (op = 41..=45)
// ============================================================================

const SPR2_VTABLE_VA: u32 = 0x668958;
const SPR2_DRY_MAX_CMDS: usize = 65536;

type ByteRange = Option<(u64, u64)>;

#[inline(always)]
fn merge_range(acc: &mut ByteRange, addr: u32, len: u32) {
    if len == 0 {
        return;
    }
    let s = u64::from(addr);
    let e = s + u64::from(len);
    match acc {
        Some((lo, hi)) => {
            if s < *lo {
                *lo = s;
            }
            if e > *hi {
                *hi = e;
            }
        }
        None => *acc = Some((s, e)),
    }
}

#[inline(always)]
fn ranges_disjoint(a: ByteRange, b: ByteRange) -> bool {
    match (a, b) {
        (Some((a0, a1)), Some((b0, b1))) => a1 <= b0 || b1 <= a0,
        _ => true,
    }
}

#[inline(always)]
fn range_disjoint_fixed(a: ByteRange, b_addr: u32, b_len: u32) -> bool {
    if b_len == 0 {
        return true;
    }
    ranges_disjoint(a, Some((u64::from(b_addr), u64::from(b_addr) + u64::from(b_len))))
}

#[derive(Clone, Copy)]
struct Spr2State {
    src: u32,
    rem: i32,
    eof: u8,
}

impl Spr2State {
    #[inline(always)]
    unsafe fn load(base: *const u8, this: u32) -> Self {
        Self {
            src: read_u32_le(base, this.wrapping_add(0x08)),
            rem: read_u32_le(base, this.wrapping_add(0x0c)) as i32,
            eof: *base.add(this.wrapping_add(0x14) as usize),
        }
    }

    #[inline(always)]
    unsafe fn store(self, base: *mut u8, this: u32) {
        write_u32_le(base, this.wrapping_add(0x08), self.src);
        write_u32_le(base, this.wrapping_add(0x0c), self.rem as u32);
        *base.add(this.wrapping_add(0x14) as usize) = self.eof;
    }
}

/// Zero-mutation dry-scan matching `0x4ba71b` (`Spr2RowSkip`, vtable[+0x0c]).
#[inline]
unsafe fn spr2_skip_dry(
    base: *const u8,
    mem_len: usize,
    state: &mut Spr2State,
    mut rows: i32,
    src_range: &mut ByteRange,
    cmds: &mut usize,
) -> bool {
    if rows < 0 || state.eof > 1 || state.rem < 0 {
        return false;
    }
    if rows == 0 || state.eof == 1 {
        return true;
    }
    if state.rem >= rows {
        state.rem -= rows;
        if state.rem == 0 {
            let Some(next) = state.src.checked_add(2) else {
                return false;
            };
            state.src = next;
        }
        return true;
    }
    if state.rem != 0 {
        rows -= state.rem;
        state.rem = 0;
        let Some(next) = state.src.checked_add(2) else {
            return false;
        };
        state.src = next;
    }
    let mut edi = rows;
    while edi > 0 {
        if *cmds >= SPR2_DRY_MAX_CMDS || !within(state.src, 2, mem_len) {
            return false;
        }
        *cmds += 1;
        merge_range(src_range, state.src, 2);
        let cmd = *base.add(state.src as usize);
        let count = u32::from(*base.add(state.src as usize + 1));
        let Some(after_hdr) = state.src.checked_add(2) else {
            return false;
        };
        state.src = after_hdr;
        match cmd {
            4 => {
                let mut step = count;
                if step == 2 {
                    if !within(state.src, 2, mem_len) {
                        return false;
                    }
                    merge_range(src_range, state.src, 2);
                    if *base.add(state.src as usize) == 5 && *base.add(state.src as usize + 1) == 0xff {
                        if !within(state.src, 4, mem_len) {
                            return false;
                        }
                        merge_range(src_range, state.src, 4);
                        step = (u32::from(*base.add(state.src as usize + 2)) << 8)
                            | u32::from(*base.add(state.src as usize + 3));
                    }
                }
                let Some(next) = state.src.checked_add(step).and_then(|v| v.checked_sub(2)) else {
                    return false;
                };
                state.src = next;
                edi -= 1;
            }
            5 => {
                state.eof = 1;
                return true;
            }
            9 => {
                if count == 0 {
                    edi -= 2;
                } else if count <= (edi as u32) {
                    edi -= count as i32;
                } else {
                    let Some(back) = state.src.checked_sub(2) else {
                        return false;
                    };
                    state.src = back;
                    state.rem = (count as i32) - edi;
                    return true;
                }
            }
            _ => {
                edi -= 1;
            }
        }
    }
    true
}

/// Validated execution matching `0x4ba71b` (`Spr2RowSkip`, vtable[+0x0c]).
#[inline]
unsafe fn spr2_skip_exec(base: *const u8, state: &mut Spr2State, mut rows: i32) {
    if rows == 0 || state.eof == 1 {
        return;
    }
    if state.rem >= rows {
        state.rem -= rows;
        if state.rem == 0 {
            state.src = state.src.wrapping_add(2);
        }
        return;
    }
    if state.rem != 0 {
        rows -= state.rem;
        state.rem = 0;
        state.src = state.src.wrapping_add(2);
    }
    let mut edi = rows;
    while edi > 0 {
        let cmd = *base.add(state.src as usize);
        let count = u32::from(*base.add(state.src as usize + 1));
        state.src = state.src.wrapping_add(2);
        match cmd {
            4 => {
                let mut step = count;
                if step == 2
                    && *base.add(state.src as usize) == 5
                    && *base.add(state.src as usize + 1) == 0xff
                {
                    step = (u32::from(*base.add(state.src as usize + 2)) << 8)
                        | u32::from(*base.add(state.src as usize + 3));
                }
                state.src = state.src.wrapping_add(step).wrapping_sub(2);
                edi -= 1;
            }
            5 => {
                state.eof = 1;
                return;
            }
            9 => {
                if count == 0 {
                    edi -= 2;
                } else if count <= (edi as u32) {
                    edi -= count as i32;
                } else {
                    state.src = state.src.wrapping_sub(2);
                    state.rem = (count as i32) - edi;
                    return;
                }
            }
            _ => {
                edi -= 1;
            }
        }
    }
}

/// Zero-mutation dry-scan matching `0x4ba5c5` (`elem_size = 1`) and `0x4ba7cf` (`elem_size = 2`).
#[inline]
#[allow(clippy::too_many_arguments)]
unsafe fn spr2_decode_row_dry(
    base: *const u8,
    mem_len: usize,
    state: &mut Spr2State,
    dst_init: u32,
    elem_size: u32,
    src_range: &mut ByteRange,
    write_range: &mut ByteRange,
    cmds: &mut usize,
) -> Option<u8> {
    if state.eof != 0 {
        return Some(0);
    }
    let mut src = state.src;
    let mut dst = dst_init;
    let mut seen_row = false;
    let mut has_pixels = 0u8;

    loop {
        if *cmds >= SPR2_DRY_MAX_CMDS || !within(src, 2, mem_len) {
            return None;
        }
        *cmds += 1;
        merge_range(src_range, src, 2);
        let cmd = *base.add(src as usize);
        let count = u32::from(*base.add(src as usize + 1));
        src = src.checked_add(2)?;
        match cmd {
            1 => {
                dst = dst.checked_add(count.checked_mul(elem_size)?)?;
            }
            2 => {
                if !within(src, 2, mem_len) {
                    return None;
                }
                merge_range(src_range, src, 2);
                src = src.checked_add(2)?;
                if count > 0 {
                    let bytes = count.checked_mul(elem_size)?;
                    if !within(dst, bytes, mem_len) {
                        return None;
                    }
                    merge_range(write_range, dst, bytes);
                    dst = dst.checked_add(bytes)?;
                }
                has_pixels = 1;
            }
            3 => {
                if count > 0 {
                    if !within(src, count, mem_len) {
                        return None;
                    }
                    merge_range(src_range, src, count);
                    let bytes = count.checked_mul(elem_size)?;
                    if !within(dst, bytes, mem_len) {
                        return None;
                    }
                    merge_range(write_range, dst, bytes);
                    dst = dst.checked_add(bytes)?;
                }
                src = src.checked_add(count)?.checked_add(1)? & !1u32;
                has_pixels = 1;
            }
            4 => {
                if seen_row {
                    src = src.checked_sub(2)?;
                    break;
                }
                if count == 2 {
                    if !within(src, 2, mem_len) {
                        return None;
                    }
                    merge_range(src_range, src, 2);
                    if *base.add(src as usize) == 5 && *base.add(src as usize + 1) == 0xff {
                        src = src.checked_add(4)?;
                    }
                }
                seen_row = true;
            }
            5 => {
                state.eof = 1;
                break;
            }
            9 => {
                let mut rem = state.rem;
                if rem == 0 {
                    if seen_row {
                        src = src.checked_sub(2)?;
                        state.rem = count as i32;
                        break;
                    }
                    rem = count as i32;
                }
                rem = rem.wrapping_sub(1);
                if rem < 0 {
                    rem = 0;
                }
                state.rem = rem;
                if rem != 0 {
                    src = src.checked_sub(2)?;
                }
                break;
            }
            _ => break,
        }
    }
    state.src = src;
    Some(has_pixels)
}

/// Validated execution matching `0x4ba5c5` (`Spr2DecodeRow`, 8-bit) into an arbitrary destination pointer.
#[inline]
unsafe fn spr2_decode_row_exec_8_ptr(base: *const u8, state: &mut Spr2State, dst_base: *mut u8) -> u8 {
    if state.eof != 0 {
        return 0;
    }
    let mut src = state.src;
    let mut dst_off = 0usize;
    let mut seen_row = false;
    let mut has_pixels = 0u8;

    loop {
        let cmd = *base.add(src as usize);
        let count = u32::from(*base.add(src as usize + 1));
        src = src.wrapping_add(2);
        match cmd {
            1 => {
                dst_off += count as usize;
            }
            2 => {
                let fill = *base.add(src as usize);
                src = src.wrapping_add(2);
                if count > 0 {
                    std::ptr::write_bytes(dst_base.add(dst_off), fill, count as usize);
                    dst_off += count as usize;
                }
                has_pixels = 1;
            }
            3 => {
                if count > 0 {
                    std::ptr::copy_nonoverlapping(
                        base.add(src as usize),
                        dst_base.add(dst_off),
                        count as usize,
                    );
                    dst_off += count as usize;
                }
                src = src.wrapping_add(count).wrapping_add(1) & !1u32;
                has_pixels = 1;
            }
            4 => {
                if seen_row {
                    src = src.wrapping_sub(2);
                    break;
                }
                if count == 2
                    && *base.add(src as usize) == 5
                    && *base.add(src as usize + 1) == 0xff
                {
                    src = src.wrapping_add(4);
                }
                seen_row = true;
            }
            5 => {
                state.eof = 1;
                break;
            }
            9 => {
                let mut rem = state.rem;
                if rem == 0 {
                    if seen_row {
                        src = src.wrapping_sub(2);
                        state.rem = count as i32;
                        break;
                    }
                    rem = count as i32;
                }
                rem = rem.wrapping_sub(1);
                if rem < 0 {
                    rem = 0;
                }
                state.rem = rem;
                if rem != 0 {
                    src = src.wrapping_sub(2);
                }
                break;
            }
            _ => break,
        }
    }
    state.src = src;
    has_pixels
}

/// Validated execution matching `0x4ba5c5` (`Spr2DecodeRow`, 8-bit).
#[inline]
unsafe fn spr2_decode_row_exec_8(base: *mut u8, state: &mut Spr2State, dst_init: u32) -> u8 {
    spr2_decode_row_exec_8_ptr(base, state, base.add(dst_init as usize))
}

/// Validated execution matching `0x4ba7cf` (`Spr2DecodePalRow`, 8->16bpp via `[this+0x10]`)
/// into an arbitrary destination pointer.
#[inline]
unsafe fn spr2_decode_row_exec_pal16_ptr(
    base: *const u8,
    state: &mut Spr2State,
    dst_base: *mut u8,
    pal_base: u32,
) -> u8 {
    if state.eof != 0 {
        return 0;
    }
    let pal_ptr = base.add(pal_base as usize);
    let mut src = state.src;
    let mut dst_off = 0usize;
    let mut seen_row = false;
    let mut has_pixels = 0u8;

    loop {
        let cmd = *base.add(src as usize);
        let count = u32::from(*base.add(src as usize + 1));
        src = src.wrapping_add(2);
        match cmd {
            1 => {
                dst_off += (count as usize) << 1;
            }
            2 => {
                let idx = usize::from(*base.add(src as usize));
                src = src.wrapping_add(2);
                if count > 0 {
                    let b0 = *pal_ptr.add(idx * 2);
                    let b1 = *pal_ptr.add(idx * 2 + 1);
                    let mut dp = dst_base.add(dst_off);
                    for _ in 0..count {
                        *dp = b0;
                        *dp.add(1) = b1;
                        dp = dp.add(2);
                    }
                    dst_off += (count as usize) << 1;
                }
                has_pixels = 1;
            }
            3 => {
                if count > 0 {
                    let sp = base.add(src as usize);
                    let mut dp = dst_base.add(dst_off);
                    for i in 0..(count as usize) {
                        let idx = usize::from(*sp.add(i));
                        let pp = pal_ptr.add(idx * 2);
                        *dp = *pp;
                        *dp.add(1) = *pp.add(1);
                        dp = dp.add(2);
                    }
                    dst_off += (count as usize) << 1;
                }
                src = src.wrapping_add(count).wrapping_add(1) & !1u32;
                has_pixels = 1;
            }
            4 => {
                if seen_row {
                    src = src.wrapping_sub(2);
                    break;
                }
                if count == 2
                    && *base.add(src as usize) == 5
                    && *base.add(src as usize + 1) == 0xff
                {
                    src = src.wrapping_add(4);
                }
                seen_row = true;
            }
            5 => {
                state.eof = 1;
                break;
            }
            9 => {
                let mut rem = state.rem;
                if rem == 0 {
                    if seen_row {
                        src = src.wrapping_sub(2);
                        state.rem = count as i32;
                        break;
                    }
                    rem = count as i32;
                }
                rem = rem.wrapping_sub(1);
                if rem < 0 {
                    rem = 0;
                }
                state.rem = rem;
                if rem != 0 {
                    src = src.wrapping_sub(2);
                }
                break;
            }
            _ => break,
        }
    }
    state.src = src;
    has_pixels
}

/// Validated execution matching `0x4ba7cf` (`Spr2DecodePalRow`, 8->16bpp via `[this+0x10]`).
#[inline]
unsafe fn spr2_decode_row_exec_pal16(
    base: *mut u8,
    state: &mut Spr2State,
    dst_init: u32,
    pal_base: u32,
) -> u8 {
    spr2_decode_row_exec_pal16_ptr(base, state, base.add(dst_init as usize), pal_base)
}

/// Pre-validated inner span for `op = 41` (`0x4c4aee`) with ARM64 NEON 16-pixel `0xff` skip,
/// reading from caller-provided `mask_ptr` / `src_c_ptr` (guest global or worker stack-local).
#[inline(always)]
#[allow(clippy::too_many_arguments)]
unsafe fn iso_z_mask_span_unchecked_ptr(
    base: *mut u8,
    mask_ptr: *mut u8,
    dst_z_base: u32,
    src_z_base: u32,
    dst_c_base: u32,
    src_c_ptr: *const u8,
    count: u32,
    z_bias: i32,
) {
    let mut i = 0u32;

    #[cfg(target_arch = "aarch64")]
    {
        use std::arch::aarch64::{vld1q_u8, vminvq_u8};
        while i + 16 <= count {
            let mv = vld1q_u8(mask_ptr.add(i as usize));
            if vminvq_u8(mv) == 0xff {
                i += 16;
                continue;
            }
            let end = i + 16;
            while i < end {
                let mp = mask_ptr.add(i as usize);
                if *mp != 0xff {
                    *mp = 0xff;
                    let off2 = i * 2;
                    let sz = read_u16_le(base, src_z_base + off2) as i32;
                    let dz = read_u16_le(base, dst_z_base + off2) as i32;
                    let z_test = sz.wrapping_add(z_bias);
                    if z_test <= dz + 1 {
                        write_u16_le(base, dst_z_base + off2, z_test as u32);
                        let p = src_c_ptr.add(off2 as usize);
                        let dp = base.add((dst_c_base + off2) as usize);
                        *dp = *p;
                        *dp.add(1) = *p.add(1);
                    }
                }
                i += 1;
            }
        }
    }

    while i < count {
        let mp = mask_ptr.add(i as usize);
        if *mp != 0xff {
            *mp = 0xff;
            let off2 = i * 2;
            let sz = read_u16_le(base, src_z_base + off2) as i32;
            let dz = read_u16_le(base, dst_z_base + off2) as i32;
            let z_test = sz.wrapping_add(z_bias);
            if z_test <= dz + 1 {
                write_u16_le(base, dst_z_base + off2, z_test as u32);
                let p = src_c_ptr.add(off2 as usize);
                let dp = base.add((dst_c_base + off2) as usize);
                *dp = *p;
                *dp.add(1) = *p.add(1);
            }
        }
        i += 1;
    }
}

/// Pre-validated inner span for `op = 41` (`0x4c4aee`) with ARM64 NEON 16-pixel `0xff` skip.
#[inline(always)]
#[allow(clippy::too_many_arguments)]
unsafe fn iso_z_mask_span_unchecked(
    base: *mut u8,
    mask_base: u32,
    dst_z_base: u32,
    src_z_base: u32,
    dst_c_base: u32,
    src_c_base: u32,
    count: u32,
    z_bias: i32,
) {
    iso_z_mask_span_unchecked_ptr(
        base,
        base.add(mask_base as usize),
        dst_z_base,
        src_z_base,
        dst_c_base,
        base.add(src_c_base as usize),
        count,
        z_bias,
    );
}

/// Pre-validated inner span for `op = 42` (`0x49ee29`) with ARM64 NEON 16-pixel `0xff` skip.
#[inline(always)]
#[allow(clippy::too_many_arguments)]
unsafe fn iso_masked_span_unchecked(
    base: *mut u8,
    mask_row: u32,
    src_row: u32,
    pal_base: u32,
    dst_z_row: u32,
    dst_c_row: u32,
    start_x: u32,
    count: u32,
    z_bias: i32,
    z_ptrs: &[u32; 8],
    z_offs: &[i32; 8],
) {
    let lut = base.add(0x668440);
    let mask_ptr = base.add(mask_row.wrapping_add(start_x) as usize);
    let src_ptr = base.add(src_row.wrapping_add(start_x) as usize);
    let pal_ptr = base.add(pal_base as usize);
    let mut i = 0u32;

    #[cfg(target_arch = "aarch64")]
    {
        use std::arch::aarch64::{vld1q_u8, vminvq_u8};
        while i + 16 <= count {
            let mv = vld1q_u8(mask_ptr.add(i as usize));
            if vminvq_u8(mv) == 0xff {
                i += 16;
                continue;
            }
            let end = i + 16;
            while i < end {
                let mp = mask_ptr.add(i as usize);
                let m = *mp;
                if m != 0xff {
                    *mp = 0xff;
                    let k = usize::from(*lut.add(usize::from(m)));
                    let x2 = start_x.wrapping_add(i).wrapping_shl(1);
                    let z_new = (read_u16_le(base, z_ptrs[k].wrapping_add(x2)) as i32)
                        .wrapping_add(z_offs[k])
                        .wrapping_add(z_bias);
                    let z_dst_addr = dst_z_row.wrapping_add(x2);
                    let z_cur = (read_u16_le(base, z_dst_addr) as i32).wrapping_add(1);
                    if z_new <= z_cur {
                        write_u16_le(base, z_dst_addr, z_new as u32);
                        let idx = usize::from(*src_ptr.add(i as usize));
                        let pp = pal_ptr.add(idx * 2);
                        let cp = base.add(dst_c_row.wrapping_add(x2) as usize);
                        *cp = *pp;
                        *cp.add(1) = *pp.add(1);
                    }
                }
                i += 1;
            }
        }
    }

    while i < count {
        let mp = mask_ptr.add(i as usize);
        let m = *mp;
        if m != 0xff {
            *mp = 0xff;
            let k = usize::from(*lut.add(usize::from(m)));
            let x2 = start_x.wrapping_add(i).wrapping_shl(1);
            let z_new = (read_u16_le(base, z_ptrs[k].wrapping_add(x2)) as i32)
                .wrapping_add(z_offs[k])
                .wrapping_add(z_bias);
            let z_dst_addr = dst_z_row.wrapping_add(x2);
            let z_cur = (read_u16_le(base, z_dst_addr) as i32).wrapping_add(1);
            if z_new <= z_cur {
                write_u16_le(base, z_dst_addr, z_new as u32);
                let idx = usize::from(*src_ptr.add(i as usize));
                let pp = pal_ptr.add(idx * 2);
                let cp = base.add(dst_c_row.wrapping_add(x2) as usize);
                *cp = *pp;
                *cp.add(1) = *pp.add(1);
            }
        }
        i += 1;
    }
}

/// `op = 41`: Whole-function lift for `0x4c4aee` (368 B, `__cdecl`, `ret`).
/// Collapses `71.3%` of all `Spr2DecodeRow (op=32)` calls + `Spr2DecodePalRow` + `Spr2RowSkip`
/// + `IsoZMaskSpan (op=20)` + `0x49a73d` into a single atomic native sprite call with ARM64 NEON.
fn iso_z_mask_draw_whole<H: KernelHost>(caller: &mut H) -> i32 {
    const MASK_BUF: u32 = 0x6c76a8;
    const COLOR_BUF: u32 = 0x6f0a98;
    let fb = |bit: u32| -> i32 {
        ZMASK_WHOLE_FB.fetch_add(1, Ordering::Relaxed);
        ZMASK_WHOLE_FB_MASK.fetch_or(1u32 << bit, Ordering::Relaxed);
        0
    };

    let esp = get_reg(caller, ESP);
    let data = caller.k_mem_mut();
    let mem_len = data.len();

    if !within(esp, 0x3c, mem_len) {
        return fb(0);
    }
    let base = data.as_mut_ptr();
    let (
        ret_addr,
        y_init,
        width,
        height,
        color_spr,
        mask_spr,
        dst_color_in,
        dst_color_stride_px,
        dst_z_in,
        dst_z_stride_px,
        clip_rect,
        src_z_row,
        draw_ctx,
        z_offset,
    ) = unsafe {
        (
            read_u32_le(base, esp),
            read_u32_le(base, esp + 0x08) as i32,
            read_u32_le(base, esp + 0x0c) as i32,
            read_u32_le(base, esp + 0x10) as i32,
            read_u32_le(base, esp + 0x14),
            read_u32_le(base, esp + 0x18),
            read_u32_le(base, esp + 0x1c),
            read_u32_le(base, esp + 0x20) as i32,
            read_u32_le(base, esp + 0x24),
            read_u32_le(base, esp + 0x28) as i32,
            read_u32_le(base, esp + 0x2c),
            read_u32_le(base, esp + 0x30),
            read_u32_le(base, esp + 0x34),
            read_u32_le(base, esp + 0x38) as i32,
        )
    };

    if clip_rect == 0
        || draw_ctx == 0
        || mask_spr == 0
        || color_spr == 0
        || !within(clip_rect, 0x10, mem_len)
        || !within(draw_ctx, 0x48, mem_len)
        || !within(mask_spr, 0x18, mem_len)
        || !within(color_spr, 0x18, mem_len)
        || !disjoint(mask_spr, 0x18, color_spr, 0x18)
        || !disjoint(clip_rect, 0x10, mask_spr, 0x18)
        || !disjoint(clip_rect, 0x10, color_spr, 0x18)
    {
        return fb(1);
    }

    let (mask_vt, color_vt, pal_base, clip_left, clip_top, clip_right, clip_bottom, z_table_obj) =
        unsafe {
            (
                read_u32_le(base, mask_spr),
                read_u32_le(base, color_spr),
                read_u32_le(base, color_spr + 0x10),
                read_u32_le(base, clip_rect) as i32,
                read_u32_le(base, clip_rect + 4) as i32,
                read_u32_le(base, clip_rect + 8) as i32,
                read_u32_le(base, clip_rect + 12) as i32,
                read_u32_le(base, draw_ctx + 0x44),
            )
        };

    // Strict vtable guard: both decompressors must be `0x668958` (`0x4ba7cf`/`0x4ba5c5`/`0x4ba71b`).
    if mask_vt != SPR2_VTABLE_VA || color_vt != SPR2_VTABLE_VA {
        return fb(2);
    }

    let x_end = width.wrapping_sub(clip_right);
    let y_end = height.wrapping_sub(clip_bottom);
    let y_cur_init = clip_top.wrapping_add(y_init);

    let (m_init, c_init) = unsafe { (Spr2State::load(base, mask_spr), Spr2State::load(base, color_spr)) };
    let mut m_dry = m_init;
    let mut c_dry = c_init;
    let mut m_src_range: ByteRange = None;
    let mut c_src_range: ByteRange = None;
    let mut cmds = 0usize;

    if clip_top > 0
        && (!unsafe { spr2_skip_dry(base, mem_len, &mut m_dry, clip_top, &mut m_src_range, &mut cmds) }
            || !unsafe { spr2_skip_dry(base, mem_len, &mut c_dry, clip_top, &mut c_src_range, &mut cmds) })
    {
        return fb(3);
    }

    if clip_top >= y_end {
        // Early-exit: only the optional `clip_top > 0` skips run.
        if clip_top > 0 {
            if !range_disjoint_fixed(m_src_range, mask_spr, 0x18)
                || !range_disjoint_fixed(m_src_range, color_spr, 0x18)
                || !range_disjoint_fixed(c_src_range, mask_spr, 0x18)
                || !range_disjoint_fixed(c_src_range, color_spr, 0x18)
            {
                return fb(4);
            }
            unsafe {
                m_dry.store(base, mask_spr);
                c_dry.store(base, color_spr);
            }
        }
        ZMASK_WHOLE_OK.fetch_add(1, Ordering::Relaxed);
        set_reg(caller, ACTUAL_RETURN, ret_addr);
        set_reg(caller, ESP, esp.wrapping_add(4));
        return 1;
    }

    let rows = y_end.wrapping_sub(clip_top);
    if rows <= 0
        || rows > 2048
        || clip_left < 0
        || clip_right < 0
        || x_end < 0
        || clip_left > 0x0010_0000
        || clip_right > 0x0010_0000
    {
        return fb(5);
    }
    let Some(c_stride_b) = dst_color_stride_px.checked_mul(2) else {
        return fb(5);
    };
    let Some(z_stride_b) = dst_z_stride_px.checked_mul(2) else {
        return fb(5);
    };
    let (dst_color_0, dst_z_0) = if clip_top > 0 {
        let Some(c_off) = clip_top.checked_mul(dst_color_stride_px).and_then(|v| v.checked_mul(2)) else {
            return fb(5);
        };
        let Some(z_off) = clip_top.checked_mul(dst_z_stride_px).and_then(|v| v.checked_mul(2)) else {
            return fb(5);
        };
        (
            dst_color_in.wrapping_add(c_off as u32),
            dst_z_in.wrapping_add(z_off as u32),
        )
    } else {
        (dst_color_in, dst_z_in)
    };

    if z_table_obj == 0 || !within(z_table_obj, 0x14, mem_len) || !within(pal_base, 512, mem_len) {
        return fb(6);
    }
    let (zoom, ctx_y_off, ctx_z_add) = unsafe {
        (
            read_u32_le(base, draw_ctx + 0x20) as i32,
            read_u32_le(base, draw_ctx + 0x24) as i32,
            read_u32_le(base, draw_ctx + 0x28) as i32,
        )
    };
    if !(0..=3).contains(&zoom) {
        return fb(7);
    }
    let row_tbl = unsafe { read_u32_le(base, z_table_obj + ((3 - zoom) as u32) * 4 + 4) };
    let base_z_idx = ctx_y_off.wrapping_add(8i32 << (zoom as u32));
    let total_z_add = ctx_z_add.wrapping_add(z_offset);

    // Pass 1: zero-mutation full-sprite dry-scan.
    let mut mask_w_range: ByteRange = None;
    let mut color_w_range: ByteRange = None;
    let mut z_tbl_range: ByteRange = None;
    let mut first_active_row: Option<u32> = None;
    let mut last_active_row: u32 = 0;

    let has_span = clip_left < x_end;
    let span_count = if has_span { (x_end - clip_left) as u32 } else { 0 };
    if span_count > 4096 {
        return fb(8);
    }

    // Precompute horizontal-band split points for `--parallel-iso` so Pass 1 snapshots
    // each band's starting `(m_dry, c_dry)` states in a single pass with zero extra scans.
    let par_enabled = crate::iso_parallel::is_parallel_iso_enabled();
    let max_bands = if par_enabled {
        crate::iso_parallel::pool_max_bands()
    } else {
        1
    };
    let try_par_bands = if par_enabled
        && max_bands >= 2
        && rows >= 8
        && has_span
        && u64::from(rows as u32) * u64::from(span_count) >= 1024
        && c_stride_b > 0
        && z_stride_b > 0
        && (c_stride_b as u32) >= span_count.wrapping_mul(2)
        && (z_stride_b as u32) >= span_count.wrapping_mul(2)
    {
        ((rows as usize) / 4).clamp(2, max_bands)
    } else {
        0
    };
    let mut par_band_starts = [0u32; 5];
    let mut par_band_states = [(m_dry, c_dry); 4];
    let mut par_next_band = 0usize;
    if try_par_bands >= 2 {
        for b in 0..try_par_bands {
            let (r0, r1) = crate::iso_parallel::band_range_usize(rows as usize, try_par_bands, b);
            par_band_starts[b] = r0 as u32;
            par_band_starts[b + 1] = r1 as u32;
        }
    }

    for r in 0..(rows as u32) {
        if try_par_bands >= 2 && par_next_band < try_par_bands && r == par_band_starts[par_next_band] {
            par_band_states[par_next_band] = (m_dry, c_dry);
            par_next_band += 1;
        }
        let Some(al) = (unsafe {
            spr2_decode_row_dry(
                base,
                mem_len,
                &mut m_dry,
                MASK_BUF,
                1,
                &mut m_src_range,
                &mut mask_w_range,
                &mut cmds,
            )
        }) else {
            return fb(9);
        };
        if al != 1 {
            if !unsafe { spr2_skip_dry(base, mem_len, &mut c_dry, 1, &mut c_src_range, &mut cmds) } {
                return fb(10);
            }
        } else {
            if unsafe {
                spr2_decode_row_dry(
                    base,
                    mem_len,
                    &mut c_dry,
                    COLOR_BUF,
                    2,
                    &mut c_src_range,
                    &mut color_w_range,
                    &mut cmds,
                )
            }
            .is_none()
            {
                return fb(11);
            }
            let z_idx = base_z_idx.wrapping_sub(y_cur_init.wrapping_add(r as i32));
            let z_slot = row_tbl.wrapping_add((z_idx as u32).wrapping_mul(2));
            if !within(z_slot, 2, mem_len) {
                return fb(12);
            }
            merge_range(&mut z_tbl_range, z_slot, 2);
            if first_active_row.is_none() {
                first_active_row = Some(r);
            }
            last_active_row = r;
        }
    }

    let mut dst_c_range: ByteRange = None;
    let mut dst_z_range: ByteRange = None;
    let mut src_z_range: ByteRange = None;
    if let Some(r0) = first_active_row {
        if clip_left > 0 {
            if !within(MASK_BUF, clip_left as u32, mem_len) {
                return fb(13);
            }
            merge_range(&mut mask_w_range, MASK_BUF, clip_left as u32);
        }
        if clip_right > 0 {
            let tail_addr = MASK_BUF.wrapping_add(x_end as u32);
            if !within(tail_addr, clip_right as u32, mem_len) {
                return fb(13);
            }
            merge_range(&mut mask_w_range, tail_addr, clip_right as u32);
        }
        if has_span {
            let x0 = clip_left as u32;
            let bytes2 = span_count * 2;
            let mask_span = MASK_BUF.wrapping_add(x0);
            let color_span = COLOR_BUF.wrapping_add(x0 * 2);
            let src_z_span = src_z_row.wrapping_add(x0 * 2);
            if !within(mask_span, span_count, mem_len)
                || !within(color_span, bytes2, mem_len)
                || !within(src_z_span, bytes2, mem_len)
            {
                return fb(14);
            }
            merge_range(&mut mask_w_range, mask_span, span_count);
            merge_range(&mut src_z_range, src_z_span, bytes2);

            let active_h = last_active_row - r0 + 1;
            let c_row0 = dst_color_0
                .wrapping_add((r0 as i32).wrapping_mul(c_stride_b) as u32)
                .wrapping_add(x0 * 2);
            let z_row0 = dst_z_0
                .wrapping_add((r0 as i32).wrapping_mul(z_stride_b) as u32)
                .wrapping_add(x0 * 2);
            let Some((dc_lo, dc_len)) = plane_bounds(c_row0, c_stride_b, bytes2, active_h, mem_len) else {
                return fb(15);
            };
            let Some((dz_lo, dz_len)) = plane_bounds(z_row0, z_stride_b, bytes2, active_h, mem_len) else {
                return fb(15);
            };
            merge_range(&mut dst_c_range, dc_lo, dc_len);
            merge_range(&mut dst_z_range, dz_lo, dz_len);
        }
    }

    // Verify all written regions are pairwise disjoint and disjoint from all read-only regions.
    let writes = [
        Some((u64::from(mask_spr), u64::from(mask_spr) + 0x18)),
        Some((u64::from(color_spr), u64::from(color_spr) + 0x18)),
        mask_w_range,
        color_w_range,
        dst_c_range,
        dst_z_range,
    ];
    let reads = [
        m_src_range,
        c_src_range,
        z_tbl_range,
        src_z_range,
        Some((u64::from(pal_base), u64::from(pal_base) + 512)),
        Some((u64::from(clip_rect), u64::from(clip_rect) + 0x10)),
        Some((u64::from(draw_ctx), u64::from(draw_ctx) + 0x48)),
        Some((u64::from(z_table_obj), u64::from(z_table_obj) + 0x14)),
    ];
    for i in 0..writes.len() {
        for j in (i + 1)..writes.len() {
            if !ranges_disjoint(writes[i], writes[j]) {
                return fb(16);
            }
        }
        for &rd in &reads {
            if !ranges_disjoint(writes[i], rd) {
                return fb(17);
            }
        }
    }
    // Also ensure `COLOR_BUF` span read does not alias dst/mask/spr.
    if has_span && first_active_row.is_some() {
        let cb_r = Some((
            u64::from(COLOR_BUF.wrapping_add((clip_left as u32) * 2)),
            u64::from(COLOR_BUF.wrapping_add((clip_left as u32) * 2)) + u64::from(span_count * 2),
        ));
        if !ranges_disjoint(cb_r, dst_c_range)
            || !ranges_disjoint(cb_r, dst_z_range)
            || !ranges_disjoint(cb_r, mask_w_range)
            || !range_disjoint_fixed(cb_r, mask_spr, 0x18)
            || !range_disjoint_fixed(cb_r, color_spr, 0x18)
        {
            return fb(18);
        }
    }

    // Pass 2: execute validated sprite rows atomically (parallel horizontal bands when `--parallel-iso`).
    let can_run_par = if try_par_bands >= 2 && first_active_row.is_some() {
        let mask_ok = match mask_w_range {
            Some((lo, hi)) => lo >= u64::from(MASK_BUF) && hi <= u64::from(MASK_BUF) + 4096,
            None => true,
        };
        let color_ok = match color_w_range {
            Some((lo, hi)) => lo >= u64::from(COLOR_BUF) && hi <= u64::from(COLOR_BUF) + 8192,
            None => true,
        };
        if mask_ok && color_ok {
            // Verify initial guest MASK_BUF span is all 0xff (always true in Sims.exe),
            // guaranteeing worker stack-local `[0xff; 4096]` is 100% bit-exact.
            let check_len = match mask_w_range {
                Some((_, hi)) => (hi - u64::from(MASK_BUF)) as usize,
                None => 0,
            };
            let init_slice = unsafe {
                std::slice::from_raw_parts(base.add(MASK_BUF as usize), check_len)
            };
            init_slice.iter().all(|&b| b == 0xff)
        } else {
            false
        }
    } else {
        false
    };

    if can_run_par {
        let base_ptr = crate::iso_parallel::SendSyncPtr(base);
        let x0 = clip_left as u32;
        let x0_2 = x0 << 1;
        crate::iso_parallel::record_zmask_parallel();
        crate::iso_parallel::dispatch_bands(try_par_bands, &|band_idx| {
            let r_start = par_band_starts[band_idx];
            let r_end = par_band_starts[band_idx + 1];
            let (mut m_st, mut c_st) = par_band_states[band_idx];
            let b = base_ptr.as_ptr();
            let mut local_mask = [0xffu8; 4096];
            let mut local_color = [0u8; 8192];
            let mut dst_c = dst_color_0.wrapping_add((r_start as i32).wrapping_mul(c_stride_b) as u32);
            let mut dst_z = dst_z_0.wrapping_add((r_start as i32).wrapping_mul(z_stride_b) as u32);
            let mut y_cur = y_cur_init.wrapping_add(r_start as i32);

            unsafe {
                for _ in r_start..r_end {
                    let al = spr2_decode_row_exec_8_ptr(b, &mut m_st, local_mask.as_mut_ptr());
                    if al != 1 {
                        spr2_skip_exec(b, &mut c_st, 1);
                    } else {
                        let _ = spr2_decode_row_exec_pal16_ptr(
                            b,
                            &mut c_st,
                            local_color.as_mut_ptr(),
                            pal_base,
                        );
                        let z_idx = base_z_idx.wrapping_sub(y_cur);
                        let z_val =
                            read_u16_le(b, row_tbl.wrapping_add((z_idx as u32) << 1)) as i16 as i32;
                        let z_bias = z_val.wrapping_add(total_z_add);
                        iso_z_mask_span_unchecked_ptr(
                            b,
                            local_mask.as_mut_ptr().add(x0 as usize),
                            dst_z.wrapping_add(x0_2),
                            src_z_row.wrapping_add(x0_2),
                            dst_c.wrapping_add(x0_2),
                            local_color.as_ptr().add(x0_2 as usize),
                            span_count,
                            z_bias,
                        );
                        if clip_left > 0 {
                            std::ptr::write_bytes(local_mask.as_mut_ptr(), 0xff, clip_left as usize);
                        }
                        if clip_right > 0 {
                            std::ptr::write_bytes(
                                local_mask.as_mut_ptr().add(x_end as usize),
                                0xff,
                                clip_right as usize,
                            );
                        }
                    }
                    y_cur = y_cur.wrapping_add(1);
                    dst_c = dst_c.wrapping_add(c_stride_b as u32);
                    dst_z = dst_z.wrapping_add(z_stride_b as u32);
                }
            }
        });
        unsafe {
            m_dry.store(base, mask_spr);
            c_dry.store(base, color_spr);
        }
    } else {
        if par_enabled {
            crate::iso_parallel::record_small_fallback();
        }
        unsafe {
            let mut m_st = m_init;
            let mut c_st = c_init;
            if clip_top > 0 {
                spr2_skip_exec(base, &mut m_st, clip_top);
                spr2_skip_exec(base, &mut c_st, clip_top);
            }
            let mut dst_c = dst_color_0;
            let mut dst_z = dst_z_0;
            let mut y_cur = y_cur_init;
            let x0 = clip_left as u32;
            let x0_2 = x0 << 1;

            for _ in 0..(rows as u32) {
                let al = spr2_decode_row_exec_8(base, &mut m_st, MASK_BUF);
                if al != 1 {
                    spr2_skip_exec(base, &mut c_st, 1);
                } else {
                    let _ = spr2_decode_row_exec_pal16(base, &mut c_st, COLOR_BUF, pal_base);
                    let z_idx = base_z_idx.wrapping_sub(y_cur);
                    let z_val =
                        read_u16_le(base, row_tbl.wrapping_add((z_idx as u32) << 1)) as i16 as i32;
                    let z_bias = z_val.wrapping_add(total_z_add);
                    if has_span {
                        iso_z_mask_span_unchecked(
                            base,
                            MASK_BUF.wrapping_add(x0),
                            dst_z.wrapping_add(x0_2),
                            src_z_row.wrapping_add(x0_2),
                            dst_c.wrapping_add(x0_2),
                            COLOR_BUF.wrapping_add(x0_2),
                            span_count,
                            z_bias,
                        );
                    }
                    if clip_left > 0 {
                        std::ptr::write_bytes(base.add(MASK_BUF as usize), 0xff, clip_left as usize);
                    }
                    if clip_right > 0 {
                        std::ptr::write_bytes(
                            base.add(MASK_BUF.wrapping_add(x_end as u32) as usize),
                            0xff,
                            clip_right as usize,
                        );
                    }
                }
                y_cur = y_cur.wrapping_add(1);
                dst_c = dst_c.wrapping_add(c_stride_b as u32);
                dst_z = dst_z.wrapping_add(z_stride_b as u32);
            }

            m_st.store(base, mask_spr);
            c_st.store(base, color_spr);
        }
    }

    ZMASK_WHOLE_OK.fetch_add(1, Ordering::Relaxed);
    set_reg(caller, ACTUAL_RETURN, ret_addr);
    set_reg(caller, ESP, esp.wrapping_add(4));
    1
}

/// `op = 42`: Whole-function lift for `0x49ee29` (492 B, `__cdecl`, `ret`).
/// Collapses `28.7%` of all `Spr2DecodeRow (op=32)` calls (both `0x49ef21` mask and `0x49ef3a` color)
/// + `Spr2RowSkip` + `IsoMaskedSpan (op=15)` + `0x49a73d` into a single native call with ARM64 NEON.
fn iso_masked_draw_whole<H: KernelHost>(caller: &mut H) -> i32 {
    const MASK_BUF: u32 = 0x6c6664;
    const COLOR_BUF: u32 = 0x6ede70;
    const MASK_LUT: u32 = 0x668440;
    const ZERO_Z_ROW: u32 = 0x668540;
    let fb = |bit: u32| -> i32 {
        MASKED_WHOLE_FB.fetch_add(1, Ordering::Relaxed);
        MASKED_WHOLE_FB_MASK.fetch_or(1u32 << bit, Ordering::Relaxed);
        0
    };

    let esp = get_reg(caller, ESP);
    let data = caller.k_mem_mut();
    let mem_len = data.len();

    if !within(esp, 0x3c, mem_len) || !within(MASK_LUT, 256, mem_len) {
        return fb(0);
    }
    let base = data.as_mut_ptr();
    let (
        ret_addr,
        y_init,
        width,
        height,
        color_spr,
        palette,
        mask_spr,
        dst_color_in,
        dst_color_stride_px,
        dst_z_in,
        dst_z_stride_px,
        clip_rect,
        src_z_row,
        draw_ctx,
    ) = unsafe {
        (
            read_u32_le(base, esp),
            read_u32_le(base, esp + 0x08) as i32,
            read_u32_le(base, esp + 0x0c) as i32,
            read_u32_le(base, esp + 0x10) as i32,
            read_u32_le(base, esp + 0x14),
            read_u32_le(base, esp + 0x18),
            read_u32_le(base, esp + 0x1c),
            read_u32_le(base, esp + 0x20),
            read_u32_le(base, esp + 0x24) as i32,
            read_u32_le(base, esp + 0x28),
            read_u32_le(base, esp + 0x2c) as i32,
            read_u32_le(base, esp + 0x30),
            read_u32_le(base, esp + 0x34),
            read_u32_le(base, esp + 0x38),
        )
    };

    if clip_rect == 0
        || draw_ctx == 0
        || mask_spr == 0
        || color_spr == 0
        || !within(clip_rect, 0x10, mem_len)
        || !within(draw_ctx, 0x48, mem_len)
        || !within(mask_spr, 0x18, mem_len)
        || !within(color_spr, 0x18, mem_len)
        || !disjoint(mask_spr, 0x18, color_spr, 0x18)
        || !disjoint(clip_rect, 0x10, mask_spr, 0x18)
        || !disjoint(clip_rect, 0x10, color_spr, 0x18)
    {
        return fb(1);
    }

    let (mask_vt, color_vt, clip_left, clip_top, clip_right, clip_bottom, z_table_obj, zoom) =
        unsafe {
            (
                read_u32_le(base, mask_spr),
                read_u32_le(base, color_spr),
                read_u32_le(base, clip_rect) as i32,
                read_u32_le(base, clip_rect + 4) as i32,
                read_u32_le(base, clip_rect + 8) as i32,
                read_u32_le(base, clip_rect + 12) as i32,
                read_u32_le(base, draw_ctx + 0x44),
                read_u32_le(base, draw_ctx + 0x20) as i32,
            )
        };

    if mask_vt != SPR2_VTABLE_VA || color_vt != SPR2_VTABLE_VA {
        return fb(2);
    }
    if !(0..=3).contains(&zoom) || z_table_obj == 0 || !within(z_table_obj, 0x4c, mem_len) {
        return fb(3);
    }

    let x_end = width.wrapping_sub(clip_right);
    let y_end = height.wrapping_sub(clip_bottom);
    let y_cur_init = y_init.wrapping_add(clip_top);

    let (m_init, c_init) = unsafe { (Spr2State::load(base, mask_spr), Spr2State::load(base, color_spr)) };
    let mut m_dry = m_init;
    let mut c_dry = c_init;
    let mut m_src_range: ByteRange = None;
    let mut c_src_range: ByteRange = None;
    let mut cmds = 0usize;

    if clip_top > 0
        && (!unsafe { spr2_skip_dry(base, mem_len, &mut m_dry, clip_top, &mut m_src_range, &mut cmds) }
            || !unsafe { spr2_skip_dry(base, mem_len, &mut c_dry, clip_top, &mut c_src_range, &mut cmds) })
    {
        return fb(4);
    }

    if clip_top >= y_end {
        if clip_top > 0 {
            if !range_disjoint_fixed(m_src_range, mask_spr, 0x18)
                || !range_disjoint_fixed(m_src_range, color_spr, 0x18)
                || !range_disjoint_fixed(c_src_range, mask_spr, 0x18)
                || !range_disjoint_fixed(c_src_range, color_spr, 0x18)
            {
                return fb(5);
            }
            unsafe {
                m_dry.store(base, mask_spr);
                c_dry.store(base, color_spr);
            }
        }
        MASKED_WHOLE_OK.fetch_add(1, Ordering::Relaxed);
        set_reg(caller, ACTUAL_RETURN, ret_addr);
        set_reg(caller, ESP, esp.wrapping_add(4));
        return 1;
    }

    let rows = y_end.wrapping_sub(clip_top);
    if rows <= 0
        || rows > 2048
        || clip_left < 0
        || clip_right < 0
        || x_end < 0
        || clip_left > 0x0010_0000
        || clip_right > 0x0010_0000
    {
        return fb(6);
    }
    if !within(palette, 512, mem_len) {
        return fb(7);
    }
    let Some(c_stride_b) = dst_color_stride_px.checked_mul(2) else {
        return fb(6);
    };
    let Some(z_stride_b) = dst_z_stride_px.checked_mul(2) else {
        return fb(6);
    };
    let (dst_color_0, dst_z_0) = if clip_top > 0 {
        let Some(c_off) = clip_top.checked_mul(dst_color_stride_px).and_then(|v| v.checked_mul(2)) else {
            return fb(6);
        };
        let Some(z_off) = clip_top.checked_mul(dst_z_stride_px).and_then(|v| v.checked_mul(2)) else {
            return fb(6);
        };
        (
            dst_color_in.wrapping_add(c_off as u32),
            dst_z_in.wrapping_add(z_off as u32),
        )
    } else {
        (dst_color_in, dst_z_in)
    };

    // Build the 8-entry z_ptrs and z_offs tables exactly as in `0x49ee88..0x49eeff`.
    let edx_shift = 8u32 << (zoom as u32);
    let z_ptrs: [u32; 8] = [
        src_z_row.wrapping_sub(edx_shift.wrapping_mul(2)),
        src_z_row.wrapping_sub(edx_shift.wrapping_mul(2).wrapping_add(2)),
        src_z_row,
        src_z_row,
        ZERO_Z_ROW,
        ZERO_Z_ROW,
        ZERO_Z_ROW,
        ZERO_Z_ROW,
    ];
    let z_step = unsafe { read_u32_le(base, z_table_obj + ((0x12 - zoom) as u32) * 4) as i32 };
    let half_z_step = z_step / 2;
    let z_offs: [i32; 8] = [
        z_step,
        z_step,
        0,
        0,
        half_z_step,
        z_step,
        half_z_step,
        z_step,
    ];

    let (row_tbl, ctx_y_off, ctx_z_add) = unsafe {
        (
            read_u32_le(base, z_table_obj + ((3 - zoom) as u32) * 4 + 4),
            read_u32_le(base, draw_ctx + 0x24) as i32,
            read_u32_le(base, draw_ctx + 0x28) as i32,
        )
    };
    let base_z_idx = ctx_y_off.wrapping_add(8i32 << (zoom as u32));

    // Verify mask LUT [0..255] entries are all < 8.
    unsafe {
        let lut = base.add(MASK_LUT as usize);
        for i in 0..255usize {
            if *lut.add(i) >= 8 {
                return fb(8);
            }
        }
    }

    // Pass 1: zero-mutation full-sprite dry-scan.
    let mut mask_w_range: ByteRange = None;
    let mut color_w_range: ByteRange = None;
    let mut z_tbl_range: ByteRange = None;
    let mut first_active_row: Option<u32> = None;
    let mut last_active_row: u32 = 0;

    let has_span = clip_left < x_end;
    let span_count = if has_span { (x_end - clip_left) as u32 } else { 0 };
    if span_count > 4096 {
        return fb(9);
    }

    for r in 0..(rows as u32) {
        let Some(al) = (unsafe {
            spr2_decode_row_dry(
                base,
                mem_len,
                &mut m_dry,
                MASK_BUF,
                1,
                &mut m_src_range,
                &mut mask_w_range,
                &mut cmds,
            )
        }) else {
            return fb(10);
        };
        if al != 1 {
            if !unsafe { spr2_skip_dry(base, mem_len, &mut c_dry, 1, &mut c_src_range, &mut cmds) } {
                return fb(11);
            }
        } else {
            if unsafe {
                spr2_decode_row_dry(
                    base,
                    mem_len,
                    &mut c_dry,
                    COLOR_BUF,
                    1,
                    &mut c_src_range,
                    &mut color_w_range,
                    &mut cmds,
                )
            }
            .is_none()
            {
                return fb(12);
            }
            let z_idx = base_z_idx.wrapping_sub(y_cur_init.wrapping_add(r as i32));
            let z_slot = row_tbl.wrapping_add((z_idx as u32).wrapping_mul(2));
            if !within(z_slot, 2, mem_len) {
                return fb(13);
            }
            merge_range(&mut z_tbl_range, z_slot, 2);
            if first_active_row.is_none() {
                first_active_row = Some(r);
            }
            last_active_row = r;
        }
    }

    let mut dst_c_range: ByteRange = None;
    let mut dst_z_range: ByteRange = None;
    let mut z_ptr_ranges: [ByteRange; 8] = [None; 8];
    if let Some(r0) = first_active_row {
        if clip_left > 0 {
            if !within(MASK_BUF, clip_left as u32, mem_len) {
                return fb(14);
            }
            merge_range(&mut mask_w_range, MASK_BUF, clip_left as u32);
        }
        if clip_right > 0 {
            let tail_addr = MASK_BUF.wrapping_add(x_end as u32);
            if !within(tail_addr, clip_right as u32, mem_len) {
                return fb(14);
            }
            merge_range(&mut mask_w_range, tail_addr, clip_right as u32);
        }
        if has_span {
            let x0 = clip_left as u32;
            let bytes2 = span_count * 2;
            let mask_span = MASK_BUF.wrapping_add(x0);
            let color_span = COLOR_BUF.wrapping_add(x0);
            if !within(mask_span, span_count, mem_len) || !within(color_span, span_count, mem_len) {
                return fb(15);
            }
            merge_range(&mut mask_w_range, mask_span, span_count);
            for k in 0..8usize {
                let zp = z_ptrs[k].wrapping_add(x0 * 2);
                if !within(zp, bytes2, mem_len) {
                    return fb(16);
                }
                merge_range(&mut z_ptr_ranges[k], zp, bytes2);
            }
            let active_h = last_active_row - r0 + 1;
            let c_row0 = dst_color_0
                .wrapping_add((r0 as i32).wrapping_mul(c_stride_b) as u32)
                .wrapping_add(x0 * 2);
            let z_row0 = dst_z_0
                .wrapping_add((r0 as i32).wrapping_mul(z_stride_b) as u32)
                .wrapping_add(x0 * 2);
            let Some((dc_lo, dc_len)) = plane_bounds(c_row0, c_stride_b, bytes2, active_h, mem_len) else {
                return fb(17);
            };
            let Some((dz_lo, dz_len)) = plane_bounds(z_row0, z_stride_b, bytes2, active_h, mem_len) else {
                return fb(17);
            };
            merge_range(&mut dst_c_range, dc_lo, dc_len);
            merge_range(&mut dst_z_range, dz_lo, dz_len);
        }
    }

    let writes = [
        Some((u64::from(mask_spr), u64::from(mask_spr) + 0x18)),
        Some((u64::from(color_spr), u64::from(color_spr) + 0x18)),
        mask_w_range,
        color_w_range,
        dst_c_range,
        dst_z_range,
    ];
    let reads = [
        m_src_range,
        c_src_range,
        z_tbl_range,
        Some((u64::from(palette), u64::from(palette) + 512)),
        Some((u64::from(MASK_LUT), u64::from(MASK_LUT) + 256)),
        Some((u64::from(clip_rect), u64::from(clip_rect) + 0x10)),
        Some((u64::from(draw_ctx), u64::from(draw_ctx) + 0x48)),
        Some((u64::from(z_table_obj), u64::from(z_table_obj) + 0x4c)),
        z_ptr_ranges[0],
        z_ptr_ranges[1],
        z_ptr_ranges[2],
        z_ptr_ranges[4],
    ];
    for i in 0..writes.len() {
        for j in (i + 1)..writes.len() {
            if !ranges_disjoint(writes[i], writes[j]) {
                return fb(18);
            }
        }
        for &rd in &reads {
            if !ranges_disjoint(writes[i], rd) {
                return fb(19);
            }
        }
    }
    if has_span && first_active_row.is_some() {
        let cb_r = Some((
            u64::from(COLOR_BUF.wrapping_add(clip_left as u32)),
            u64::from(COLOR_BUF.wrapping_add(clip_left as u32)) + u64::from(span_count),
        ));
        if !ranges_disjoint(cb_r, dst_c_range)
            || !ranges_disjoint(cb_r, dst_z_range)
            || !ranges_disjoint(cb_r, mask_w_range)
            || !range_disjoint_fixed(cb_r, mask_spr, 0x18)
            || !range_disjoint_fixed(cb_r, color_spr, 0x18)
        {
            return fb(20);
        }
    }

    // Pass 2: execute validated sprite rows atomically.
    unsafe {
        let mut m_st = m_init;
        let mut c_st = c_init;
        if clip_top > 0 {
            spr2_skip_exec(base, &mut m_st, clip_top);
            spr2_skip_exec(base, &mut c_st, clip_top);
        }
        let mut dst_c = dst_color_0;
        let mut dst_z = dst_z_0;
        let mut y_cur = y_cur_init;
        let x0 = clip_left as u32;

        for _ in 0..(rows as u32) {
            let al = spr2_decode_row_exec_8(base, &mut m_st, MASK_BUF);
            if al != 1 {
                spr2_skip_exec(base, &mut c_st, 1);
            } else {
                let _ = spr2_decode_row_exec_8(base, &mut c_st, COLOR_BUF);
                let z_idx = base_z_idx.wrapping_sub(y_cur);
                let z_val = read_u16_le(base, row_tbl.wrapping_add((z_idx as u32) << 1)) as i16 as i32;
                let z_bias = z_val.wrapping_add(ctx_z_add);
                if has_span {
                    iso_masked_span_unchecked(
                        base,
                        MASK_BUF,
                        COLOR_BUF,
                        palette,
                        dst_z,
                        dst_c,
                        x0,
                        span_count,
                        z_bias,
                        &z_ptrs,
                        &z_offs,
                    );
                }
                if clip_left > 0 {
                    std::ptr::write_bytes(base.add(MASK_BUF as usize), 0xff, clip_left as usize);
                }
                if clip_right > 0 {
                    std::ptr::write_bytes(
                        base.add(MASK_BUF.wrapping_add(x_end as u32) as usize),
                        0xff,
                        clip_right as usize,
                    );
                }
            }
            y_cur = y_cur.wrapping_add(1);
            dst_c = dst_c.wrapping_add(c_stride_b as u32);
            dst_z = dst_z.wrapping_add(z_stride_b as u32);
        }

        m_st.store(base, mask_spr);
        c_st.store(base, color_spr);
    }

    MASKED_WHOLE_OK.fetch_add(1, Ordering::Relaxed);
    set_reg(caller, ACTUAL_RETURN, ret_addr);
    set_reg(caller, ESP, esp.wrapping_add(4));
    1
}

/// Exact step-halving search matching `0x49da22` (`BinSearch40`).
#[inline(always)]
unsafe fn bin_search_40_inner(
    base: *const u8,
    begin: u32,
    count: i32,
    start_idx: i32,
    key: i32,
) -> i32 {
    let mut pos = start_idx;
    let mut step = (count as u32) >> 1;
    while step != 0 {
        let mid = pos.wrapping_add(step as i32);
        if mid < count {
            let val = read_u32_le(base, begin.wrapping_add((mid as u32).wrapping_mul(40)).wrapping_add(4)) as i32;
            if val < key {
                pos = mid;
                continue;
            }
        }
        step >>= 1;
    }
    pos
}

/// Precomputed per-column work descriptor for E2.3 (`0x49d3f7` unclipped / `0x49dc44` clipped).
#[derive(Clone, Copy, Default)]
struct FloorTileCol {
    col_idx: u8,
    x: i32,
    y_unclipped: i32,
    span_h: i32,
    u_val: i32,
    u_step: i32,
    v_val: i32,
    v_step: i32,
    y_draw: i32,
    h_draw: i32,
    u_draw: i32,
    v_draw: i32,
    wall_begin: u32,
    wall_end: u32,
    wall_cur_start: u32,
    wall_cur_end: u32,
}

#[inline(always)]
unsafe fn floor_tex_data_disjoint(
    tex_row_cache: &[u32; 256],
    vi_min: i32,
    vi_max: i32,
    u_lo_b: u32,
    u_span_b: u32,
    bbox: ByteRange,
    target_addr: u32,
    target_len: u32,
) -> bool {
    if target_len == 0 || range_disjoint_fixed(bbox, target_addr, target_len) {
        return true;
    }
    for vi in vi_min..=vi_max {
        let r_addr = (*tex_row_cache.get_unchecked(vi as usize)).wrapping_add(u_lo_b);
        if !disjoint(r_addr, u_span_b, target_addr, target_len) {
            return false;
        }
    }
    true
}

#[inline(always)]
unsafe fn floor_tex_data_disjoint_range(
    tex_row_cache: &[u32; 256],
    vi_min: i32,
    vi_max: i32,
    u_lo_b: u32,
    u_span_b: u32,
    bbox: ByteRange,
    target: ByteRange,
) -> bool {
    match target {
        Some((lo, hi)) if hi > lo => floor_tex_data_disjoint(
            tex_row_cache,
            vi_min,
            vi_max,
            u_lo_b,
            u_span_b,
            bbox,
            lo as u32,
            (hi - lo) as u32,
        ),
        _ => true,
    }
}

#[inline(always)]
unsafe fn wall_tex_px_disjoint(
    base: *const u8,
    cols: &[FloorTileCol],
    tex_rows_0: u32,
    tex_u_max: i32,
    tex_v_max: i32,
    bbox: ByteRange,
    target_addr: u32,
    target_len: u32,
) -> bool {
    if target_len == 0 || range_disjoint_fixed(bbox, target_addr, target_len) {
        return true;
    }
    for c in cols {
        if c.wall_cur_start >= c.wall_cur_end {
            continue;
        }
        let span_f = f64::from(c.span_h);
        let mut cur = c.wall_cur_start;
        while cur < c.wall_cur_end {
            let t_f32 = read_f32_bits(base, cur + 0x10);
            let dy_e = ((span_f * f64::from(t_f32)) as i64) as i32;
            let mut u_idx = (c.u_val.wrapping_add(c.u_step.wrapping_mul(dy_e)) >> 8)
                .wrapping_add(read_u32_le(base, cur + 0x14) as i32);
            if u_idx < 0 {
                u_idx = 0;
            } else if u_idx >= tex_u_max {
                u_idx = tex_u_max - 1;
            }
            let mut v_idx = c.v_val.wrapping_add(c.v_step.wrapping_mul(dy_e)) >> 8;
            if v_idx < 0 {
                v_idx = 0;
            } else if v_idx >= tex_v_max {
                v_idx = tex_v_max - 1;
            }
            let rp_addr = tex_rows_0.wrapping_add((v_idx as u32).wrapping_mul(4));
            let row = read_u32_le(base, rp_addr);
            let px_addr = row.wrapping_add((u_idx as u32).wrapping_shl(4));
            if !disjoint(px_addr, 2, target_addr, target_len) {
                return false;
            }
            cur += 40;
        }
    }
    true
}

#[inline(always)]
unsafe fn wall_tex_px_disjoint_range(
    base: *const u8,
    cols: &[FloorTileCol],
    tex_rows_0: u32,
    tex_u_max: i32,
    tex_v_max: i32,
    bbox: ByteRange,
    target: ByteRange,
) -> bool {
    match target {
        Some((lo, hi)) if hi > lo => wall_tex_px_disjoint(
            base,
            cols,
            tex_rows_0,
            tex_u_max,
            tex_v_max,
            bbox,
            lo as u32,
            (hi - lo) as u32,
        ),
        _ => true,
    }
}

/// `op = 43` (`clipped = false`, `0x49d3f7`, 1,309 B) and `op = 44` (`clipped = true`, `0x49dc44`, 1,197 B).
/// Whole-function diamond floor/terrain tile rasterizer collapsing `IsoFloorSpan (op=12)` +
/// `IsoWallCols (op=14)` + `IsoUvSpan (op=25)` into 1 native call with single-pass pre-validated writes.
fn iso_floor_tile_whole<H: KernelHost>(caller: &mut H, clipped: bool) -> i32 {
    const G_COLOR_PITCH: u32 = 0x6f0bbc;
    const G_CLIP_TOP: u32 = 0x6f0bc0;
    const G_CLIP_LEFT: u32 = 0x6f0bc2;
    const G_CLIP_BOTTOM: u32 = 0x6f0bc4;
    const G_CLIP_RIGHT: u32 = 0x6f0bc6;
    const G_COLOR_BASE: u32 = 0x6f0bcc;
    const G_Z_BASE: u32 = 0x6f0bd0;
    const G_Z_PITCH: u32 = 0x6f0bd4;

    let fb = |bit: u32| -> i32 {
        if clipped {
            FLOOR_CLIP_FB.fetch_add(1, Ordering::Relaxed);
            FLOOR_CLIP_FB_MASK.fetch_or(1u32 << bit, Ordering::Relaxed);
        } else {
            FLOOR_UNCLIP_FB.fetch_add(1, Ordering::Relaxed);
            FLOOR_UNCLIP_FB_MASK.fetch_or(1u32 << bit, Ordering::Relaxed);
        }
        0
    };

    let this = get_reg(caller, ECX);
    let esp = get_reg(caller, ESP);

    let data = caller.k_mem_mut();
    let mem_len = data.len();

    if !within(esp, 0x14, mem_len)
        || !within(this, 0x380, mem_len)
        || !within(G_COLOR_PITCH, 0x20, mem_len)
    {
        return fb(0);
    }

    let base = data.as_mut_ptr();
    let (ret_addr, x_base, y_base, heights_ptr, zoom) = unsafe {
        (
            read_u32_le(base, esp),
            read_u32_le(base, esp + 0x04) as i32,
            read_u32_le(base, esp + 0x08) as i32,
            read_u32_le(base, esp + 0x0c),
            read_u32_le(base, esp + 0x10) as i32,
        )
    };
    if !(0..=3).contains(&zoom) || !within(heights_ptr, 4, mem_len) {
        return fb(1);
    }

    let (
        h0,
        h1,
        h2,
        h3,
        u0,
        u1,
        u2,
        u3,
        v0,
        v1,
        v2,
        v3,
        use_alt,
        tex_rows_0,
        tex_rows_1,
        tex_u_max,
        tex_v_max,
        wall_range_len,
        wall_range_start,
        dec_wall_h,
        z0,
        z1,
        z_wall_u16,
    ) = unsafe {
        (
            i32::from(*base.add(heights_ptr as usize)),
            i32::from(*base.add(heights_ptr as usize + 1)),
            i32::from(*base.add(heights_ptr as usize + 2)),
            i32::from(*base.add(heights_ptr as usize + 3)),
            i32::from(*base.add((this + 0x0c) as usize)),
            i32::from(*base.add((this + 0x0d) as usize)),
            i32::from(*base.add((this + 0x0e) as usize)),
            i32::from(*base.add((this + 0x0f) as usize)),
            i32::from(*base.add((this + 0x360) as usize)),
            i32::from(*base.add((this + 0x361) as usize)),
            i32::from(*base.add((this + 0x362) as usize)),
            i32::from(*base.add((this + 0x363) as usize)),
            read_u32_le(base, this + 0x37c) != 0,
            read_u32_le(base, this + 0x70),
            read_u32_le(base, this + 0x78),
            read_u32_le(base, this + 0x4c) as i32,
            read_u32_le(base, this + 0x7c) as i32,
            read_u32_le(base, this + 0x370) as i32,
            read_u32_le(base, this + 0x374) as i32,
            *base.add((this + 0x378) as usize),
            read_u32_le(base, this + 0x18),
            read_u32_le(base, this + 0x1c),
            read_u16_le(base, this + 0x18) as u16,
        )
    };
    let tex_rows = if use_alt { tex_rows_1 } else { tex_rows_0 };
    let has_walls = wall_range_len != 0;

    let (color_pitch, color_base, z_base, z_pitch, clip_y_min, clip_x_min, clip_y_max, clip_x_max) =
        unsafe {
            (
                read_u32_le(base, G_COLOR_PITCH) as i32,
                read_u32_le(base, G_COLOR_BASE),
                read_u32_le(base, G_Z_BASE),
                read_u32_le(base, G_Z_PITCH) as i32,
                read_u16_le(base, G_CLIP_TOP) as i16 as i32,
                read_u16_le(base, G_CLIP_LEFT) as i16 as i32,
                read_u16_le(base, G_CLIP_BOTTOM) as i16 as i32,
                read_u16_le(base, G_CLIP_RIGHT) as i16 as i32,
            )
        };

    let full_w = 16i32 << (zoom as u32);
    let half_w = 8i32 << (zoom as u32);
    let shift1 = (zoom + 1) as u32;
    let dh_span = h1 - h3 + 4;
    let dy_left = h1 - h0 + 2;
    let dy_right = h1 - h2 + 2;

    let (col_start, col_end) = if clipped {
        let ce = if x_base.wrapping_add(full_w) > clip_x_max {
            clip_x_max.wrapping_sub(x_base) & 0xfffc
        } else {
            full_w
        };
        let cs = if x_base < clip_x_min {
            clip_x_min.wrapping_sub(x_base).wrapping_add(3) & 0xfffc
        } else {
            0
        };
        (cs, ce)
    } else {
        (0, full_w)
    };

    // Build exact column schedule (at most 32 columns for zoom <= 3) in exact x86 order:
    // Left half ascending, then Right half descending.
    let mut cols = [FloorTileCol::default(); 32];
    let mut num_cols = 0usize;

    // Left half
    let left_limit = col_end.min(half_w);
    if col_start < left_limit {
        let steps_l = col_start / 4;
        let du_top = ((u1 - u0) << 8) >> shift1;
        let du_bot = ((u3 - u0) << 8) >> shift1;
        let dv_top = ((v1 - v0) << 8) >> shift1;
        let dv_bot = ((v3 - v0) << 8) >> shift1;
        let mut u_top = (u0 << 8).wrapping_add(du_top.wrapping_mul(steps_l));
        let mut u_bot = (u0 << 8).wrapping_add(du_bot.wrapping_mul(steps_l));
        let mut v_top = (v0 << 8).wrapping_add(dv_top.wrapping_mul(steps_l));
        let mut v_bot = (v0 << 8).wrapping_add(dv_bot.wrapping_mul(steps_l));
        let mut y_cur = y_base
            .wrapping_sub(h0 << shift1)
            .wrapping_sub(steps_l.wrapping_mul(dy_left));
        let mut span_h = steps_l.wrapping_mul(dh_span) - h3 + h0 + 2;

        let mut col = col_start;
        while col < left_limit {
            if col < 0 || col >= full_w || (col & 3) != 0 || num_cols >= 32 {
                return fb(2);
            }
            let (u_val, u_step, v_val, v_step) = if span_h != 0 {
                let Some(us) = u_bot.wrapping_sub(u_top).checked_div(span_h) else {
                    return fb(2);
                };
                let Some(vs) = v_bot.wrapping_sub(v_top).checked_div(span_h) else {
                    return fb(2);
                };
                (u_top, us, v_top, vs)
            } else {
                (0, 0, 0, 0)
            };
            let (mut y_draw, mut h_draw, mut u_draw, mut v_draw) = (y_cur, span_h, u_val, v_val);
            if clipped {
                if y_cur < clip_y_min {
                    let delta = clip_y_min.wrapping_sub(y_cur);
                    h_draw = h_draw.wrapping_sub(delta);
                    u_draw = u_draw.wrapping_add(u_step.wrapping_mul(delta));
                    v_draw = v_draw.wrapping_add(v_step.wrapping_mul(delta));
                    y_draw = clip_y_min;
                }
                if y_draw.wrapping_add(h_draw) > clip_y_max {
                    h_draw = clip_y_max.wrapping_sub(y_draw);
                }
            }
            cols[num_cols] = FloorTileCol {
                col_idx: (col / 4) as u8,
                x: x_base.wrapping_add(col),
                y_unclipped: y_cur,
                span_h,
                u_val,
                u_step,
                v_val,
                v_step,
                y_draw,
                h_draw,
                u_draw,
                v_draw,
                wall_begin: 0,
                wall_end: 0,
                wall_cur_start: 0,
                wall_cur_end: 0,
            };
            num_cols += 1;

            col += 4;
            y_cur = y_cur.wrapping_sub(dy_left);
            span_h = span_h.wrapping_add(dh_span);
            u_top = u_top.wrapping_add(du_top);
            u_bot = u_bot.wrapping_add(du_bot);
            v_top = v_top.wrapping_add(dv_top);
            v_bot = v_bot.wrapping_add(dv_bot);
        }
    }

    // Right half (descending)
    let right_limit = col_start.max(half_w);
    let mut col = col_end.wrapping_sub(4);
    if col >= right_limit {
        let skip_r = full_w.wrapping_sub(col_end);
        let steps_r = skip_r / 4;
        let du_top = ((u1 - u2) << 8) >> shift1;
        let du_bot = ((u3 - u2) << 8) >> shift1;
        let dv_top = ((v1 - v2) << 8) >> shift1;
        let dv_bot = ((v3 - v2) << 8) >> shift1;
        let mut u_top = (u2 << 8).wrapping_add(du_top.wrapping_mul(steps_r));
        let mut u_bot = (u2 << 8).wrapping_add(du_bot.wrapping_mul(steps_r));
        let mut v_top = (v2 << 8).wrapping_add(dv_top.wrapping_mul(steps_r));
        let mut v_bot = (v2 << 8).wrapping_add(dv_bot.wrapping_mul(steps_r));
        let mut y_cur = y_base
            .wrapping_sub(steps_r.wrapping_mul(dy_right))
            .wrapping_sub(h2 << shift1);
        let mut span_h = steps_r.wrapping_mul(dh_span) - h3 + h2 + 2;

        while col >= right_limit {
            if col < 0 || col >= full_w || (col & 3) != 0 || num_cols >= 32 {
                return fb(3);
            }
            // Right half adds UV deltas BEFORE computing DDA on each column.
            u_top = u_top.wrapping_add(du_top);
            u_bot = u_bot.wrapping_add(du_bot);
            v_top = v_top.wrapping_add(dv_top);
            v_bot = v_bot.wrapping_add(dv_bot);
            let (u_val, u_step, v_val, v_step) = if span_h != 0 {
                let Some(us) = u_bot.wrapping_sub(u_top).checked_div(span_h) else {
                    return fb(3);
                };
                let Some(vs) = v_bot.wrapping_sub(v_top).checked_div(span_h) else {
                    return fb(3);
                };
                (u_top, us, v_top, vs)
            } else {
                (0, 0, 0, 0)
            };
            let (mut y_draw, mut h_draw, mut u_draw, mut v_draw) = (y_cur, span_h, u_val, v_val);
            if clipped {
                if y_cur < clip_y_min {
                    let delta = clip_y_min.wrapping_sub(y_cur);
                    h_draw = h_draw.wrapping_sub(delta);
                    u_draw = u_draw.wrapping_add(u_step.wrapping_mul(delta));
                    v_draw = v_draw.wrapping_add(v_step.wrapping_mul(delta));
                    y_draw = clip_y_min;
                }
                if y_draw.wrapping_add(h_draw) > clip_y_max {
                    h_draw = clip_y_max.wrapping_sub(y_draw);
                }
            }
            cols[num_cols] = FloorTileCol {
                col_idx: (col / 4) as u8,
                x: x_base.wrapping_add(col),
                y_unclipped: y_cur,
                span_h,
                u_val,
                u_step,
                v_val,
                v_step,
                y_draw,
                h_draw,
                u_draw,
                v_draw,
                wall_begin: 0,
                wall_end: 0,
                wall_cur_start: 0,
                wall_cur_end: 0,
            };
            num_cols += 1;

            col -= 4;
            y_cur = y_cur.wrapping_sub(dy_right);
            span_h = span_h.wrapping_add(dh_span);
        }
    }

    if num_cols == 0 {
        if clipped {
            FLOOR_CLIP_OK.fetch_add(1, Ordering::Relaxed);
        } else {
            FLOOR_UNCLIP_OK.fetch_add(1, Ordering::Relaxed);
        }
        set_reg(caller, ACTUAL_RETURN, ret_addr);
        set_reg(caller, ESP, esp.wrapping_add(0x14));
        return 1;
    }

    // Single O(num_cols <= 32) pre-validation pass:
    // Computes tight framebuffer write ranges, tile-wide [ui_min..=ui_max] / [vi_min..=vi_max],
    // caches floor texture row pointers, and validates all wall entries + wall column writes.
    let mut dc_range: ByteRange = None;
    let mut dz_range: ByteRange = None;
    let mut wall_tex_rows_range: ByteRange = None;
    let mut wall_tex_px_range: ByteRange = None;
    let mut any_floor_pixels = false;
    let mut ui_min = i32::MAX;
    let mut ui_max = i32::MIN;
    let mut vi_min = i32::MAX;
    let mut vi_max = i32::MIN;

    for c in &mut cols[..num_cols] {
        if c.h_draw > 0 {
            let h_u = c.h_draw as u32;
            let u_last = i64::from(c.u_draw) + i64::from(c.h_draw - 1) * i64::from(c.u_step);
            let v_last = i64::from(c.v_draw) + i64::from(c.h_draw - 1) * i64::from(c.v_step);
            if u_last < i64::from(i32::MIN)
                || u_last > i64::from(i32::MAX)
                || v_last < i64::from(i32::MIN)
                || v_last > i64::from(i32::MAX)
            {
                return fb(4);
            }
            let u0i = c.u_draw >> 8;
            let u1i = (u_last as i32) >> 8;
            let v0i = c.v_draw >> 8;
            let v1i = (v_last as i32) >> 8;
            ui_min = ui_min.min(u0i.min(u1i));
            ui_max = ui_max.max(u0i.max(u1i));
            vi_min = vi_min.min(v0i.min(v1i));
            vi_max = vi_max.max(v0i.max(v1i));
            any_floor_pixels = true;

            let dst_c_start = color_base
                .wrapping_add((c.y_draw.wrapping_mul(color_pitch)) as u32)
                .wrapping_add((c.x.wrapping_mul(2)) as u32);
            let dst_z_start = z_base
                .wrapping_add((c.y_draw.wrapping_mul(z_pitch)) as u32)
                .wrapping_add((c.x.wrapping_mul(2)) as u32);
            let Some((c_lo, c_len)) = plane_bounds(dst_c_start, color_pitch, 8, h_u, mem_len) else {
                return fb(5);
            };
            let Some((z_lo, z_len)) = plane_bounds(dst_z_start, z_pitch, 8, h_u, mem_len) else {
                return fb(5);
            };
            merge_range(&mut dc_range, c_lo, c_len);
            merge_range(&mut dz_range, z_lo, z_len);
        }

        if has_walls && c.span_h > 0 {
            let list_ptr = this.wrapping_add(0xe0 + u32::from(c.col_idx) * 20);
            let (begin, end) = unsafe {
                (
                    read_u32_le(base, list_ptr),
                    read_u32_le(base, list_ptr + 4),
                )
            };
            if end < begin
                || (end - begin) > i32::MAX as u32
                || (end - begin) % 40 != 0
                || !within(begin, end - begin, mem_len)
            {
                return fb(6);
            }
            let total_entries = ((end - begin) / 40) as i32;
            let idx0 = unsafe { bin_search_40_inner(base, begin, total_entries, 0, wall_range_start) };
            let idx1 = unsafe {
                bin_search_40_inner(
                    base,
                    begin,
                    total_entries,
                    idx0,
                    wall_range_start.wrapping_add(wall_range_len),
                )
            };
            let cur_start = begin.wrapping_add((idx0 as u32).wrapping_mul(40));
            let cur_end = begin.wrapping_add((idx1 as u32).wrapping_mul(40));
            c.wall_begin = begin;
            c.wall_end = end;
            c.wall_cur_start = cur_start;
            c.wall_cur_end = cur_end;

            if cur_start != cur_end {
                if tex_u_max <= 0 || tex_v_max <= 0 {
                    return fb(7);
                }
                let span_f = f64::from(c.span_h);
                let mut cur = cur_start;
                while cur < cur_end {
                    let t_f32 = unsafe { read_f32_bits(base, cur + 0x10) };
                    let prod = span_f * f64::from(t_f32);
                    if !prod.is_finite() || prod <= -2_147_483_648.0 || prod >= 2_147_483_648.0 {
                        return fb(8);
                    }
                    let dy_e = (prod as i64) as i32;
                    let entry_y = dy_e.wrapping_add(c.y_unclipped);
                    let entry_x = (unsafe { read_u32_le(base, cur + 0x0c) } as i32).wrapping_add(c.x);
                    let mut entry_h = unsafe { read_u32_le(base, cur + 0x08) } as i32;
                    if dec_wall_h != 0 {
                        entry_h = entry_h.wrapping_sub(1);
                        if entry_h == 0 {
                            entry_h = 1;
                        }
                    }
                    let mut u_idx = (c.u_val.wrapping_add(c.u_step.wrapping_mul(dy_e)) >> 8)
                        .wrapping_add(unsafe { read_u32_le(base, cur + 0x14) } as i32);
                    if u_idx < 0 {
                        u_idx = 0;
                    } else if u_idx >= tex_u_max {
                        u_idx = tex_u_max - 1;
                    }
                    let mut v_idx = c.v_val.wrapping_add(c.v_step.wrapping_mul(dy_e)) >> 8;
                    if v_idx < 0 {
                        v_idx = 0;
                    } else if v_idx >= tex_v_max {
                        v_idx = tex_v_max - 1;
                    }
                    let rp_addr = tex_rows_0.wrapping_add((v_idx as u32).wrapping_mul(4));
                    if !within(rp_addr, 4, mem_len) {
                        return fb(9);
                    }
                    merge_range(&mut wall_tex_rows_range, rp_addr, 4);
                    let row = unsafe { read_u32_le(base, rp_addr) };
                    let px_addr = row.wrapping_add((u_idx as u32).wrapping_shl(4));
                    if !within(px_addr, 2, mem_len) {
                        return fb(9);
                    }
                    merge_range(&mut wall_tex_px_range, px_addr, 2);

                    if !use_alt {
                        let col_draw = if clipped {
                            let y_top = entry_y.wrapping_sub(entry_h).wrapping_add(1);
                            if entry_x < 0
                                || entry_x >= clip_x_max
                                || entry_y < clip_y_min
                                || y_top >= clip_y_max
                            {
                                None
                            } else {
                                let y0 = y_top.max(clip_y_min);
                                let y1 = entry_y.min(clip_y_max - 1);
                                if y1 < y0 {
                                    None
                                } else {
                                    Some((y1, (y1 - y0 + 1) as u32))
                                }
                            }
                        } else if entry_h > 0 {
                            Some((entry_y, entry_h as u32))
                        } else {
                            None
                        };
                        if let Some((y_start, cnt)) = col_draw {
                            let c_hi = color_base
                                .wrapping_add((y_start as u32).wrapping_mul(color_pitch as u32))
                                .wrapping_add((entry_x as u32).wrapping_shl(1));
                            let z_hi = z_base
                                .wrapping_add((y_start as u32).wrapping_mul(z_pitch as u32))
                                .wrapping_add((entry_x as u32).wrapping_shl(1));
                            let Some(neg_cp) = color_pitch.checked_neg() else {
                                return fb(10);
                            };
                            let Some(neg_zp) = z_pitch.checked_neg() else {
                                return fb(10);
                            };
                            let Some((wc_lo, wc_len)) = plane_bounds(c_hi, neg_cp, 2, cnt, mem_len) else {
                                return fb(10);
                            };
                            let Some((wz_lo, wz_len)) = plane_bounds(z_hi, neg_zp, 2, cnt, mem_len) else {
                                return fb(10);
                            };
                            merge_range(&mut dc_range, wc_lo, wc_len);
                            merge_range(&mut dz_range, wz_lo, wz_len);
                        }
                    }
                    cur += 40;
                }
            }
        }
    }

    // Validate & cache floor texture row pointers ONCE for the entire tile (zero per-pixel checks!).
    let mut tex_row_cache = [0u32; 256];
    let mut floor_tex_rows_range: ByteRange = None;
    let mut floor_tex_data_range: ByteRange = None;
    let mut floor_u_lo_b: u32 = 0;
    let mut floor_u_span_b: u32 = 0;
    if any_floor_pixels {
        if ui_min < 0 || vi_min < 0 || vi_max >= 256 {
            return fb(11);
        }
        let rows_start = tex_rows.wrapping_add((vi_min as u32) * 4);
        let rows_len = ((vi_max - vi_min + 1) as u32) * 4;
        if !within(rows_start, rows_len, mem_len) {
            return fb(12);
        }
        merge_range(&mut floor_tex_rows_range, rows_start, rows_len);

        let u_start_off = (ui_min as u32).checked_mul(16);
        let u_end_off = (ui_max as u32).checked_add(1).and_then(|v| v.checked_mul(16));
        let (Some(u_lo_b), Some(u_hi_b)) = (u_start_off, u_end_off) else {
            return fb(12);
        };
        let u_span_b = u_hi_b - u_lo_b;
        floor_u_lo_b = u_lo_b;
        floor_u_span_b = u_span_b;
        for vi in vi_min..=vi_max {
            let row = unsafe { read_u32_le(base, tex_rows.wrapping_add((vi as u32) * 4)) };
            let r_addr = row.wrapping_add(u_lo_b);
            if !within(r_addr, u_span_b, mem_len) {
                return fb(13);
            }
            tex_row_cache[vi as usize] = row;
            merge_range(&mut floor_tex_data_range, r_addr, u_span_b);
        }
    }

    // Verify non-aliasing between framebuffer/wall/this writes and all read-only inputs.
    // Pass 2 only mutates `this` inside `[this + 0xe0, this + 0x360)` (when `has_walls || clipped`).
    let this_write: Option<(u32, u32)> = if has_walls || clipped {
        Some((this.wrapping_add(0xe0), 0x280))
    } else {
        None
    };

    // fb(14): Core framebuffer / struct / global aliasing.
    if !range_disjoint_fixed(dc_range, this, 0x380)
        || !range_disjoint_fixed(dz_range, this, 0x380)
        || !range_disjoint_fixed(dc_range, heights_ptr, 4)
        || !range_disjoint_fixed(dz_range, heights_ptr, 4)
        || !range_disjoint_fixed(dc_range, G_COLOR_PITCH, 0x20)
        || !range_disjoint_fixed(dz_range, G_COLOR_PITCH, 0x20)
        || !ranges_disjoint(dc_range, dz_range)
    {
        return fb(14);
    }

    // fb(15): Floor texture rows / data aliasing (two-tier exact per-row check on bbox overlap).
    if !ranges_disjoint(dc_range, floor_tex_rows_range)
        || !ranges_disjoint(dz_range, floor_tex_rows_range)
        || unsafe {
            !floor_tex_data_disjoint_range(
                &tex_row_cache,
                vi_min,
                vi_max,
                floor_u_lo_b,
                floor_u_span_b,
                floor_tex_data_range,
                dc_range,
            ) || !floor_tex_data_disjoint_range(
                &tex_row_cache,
                vi_min,
                vi_max,
                floor_u_lo_b,
                floor_u_span_b,
                floor_tex_data_range,
                dz_range,
            )
        }
        || this_write.is_some_and(|(tw_addr, tw_len)| {
            !range_disjoint_fixed(floor_tex_rows_range, tw_addr, tw_len)
                || unsafe {
                    !floor_tex_data_disjoint(
                        &tex_row_cache,
                        vi_min,
                        vi_max,
                        floor_u_lo_b,
                        floor_u_span_b,
                        floor_tex_data_range,
                        tw_addr,
                        tw_len,
                    )
                }
        })
    {
        return fb(15);
    }

    // fb(16): Wall texture row-pointer / pixel aliasing (split + two-tier exact check).
    if !ranges_disjoint(dc_range, wall_tex_rows_range)
        || !ranges_disjoint(dz_range, wall_tex_rows_range)
        || unsafe {
            !wall_tex_px_disjoint_range(
                base,
                &cols[..num_cols],
                tex_rows_0,
                tex_u_max,
                tex_v_max,
                wall_tex_px_range,
                dc_range,
            ) || !wall_tex_px_disjoint_range(
                base,
                &cols[..num_cols],
                tex_rows_0,
                tex_u_max,
                tex_v_max,
                wall_tex_px_range,
                dz_range,
            )
        }
        || this_write.is_some_and(|(tw_addr, tw_len)| {
            !range_disjoint_fixed(wall_tex_rows_range, tw_addr, tw_len)
                || unsafe {
                    !wall_tex_px_disjoint(
                        base,
                        &cols[..num_cols],
                        tex_rows_0,
                        tex_u_max,
                        tex_v_max,
                        wall_tex_px_range,
                        tw_addr,
                        tw_len,
                    )
                }
        })
    {
        return fb(16);
    }

    // fb(17): Active column wall entries & `this_write` vs globals / cross-column overlap.
    if this_write.is_some_and(|(tw_addr, tw_len)| !disjoint(tw_addr, tw_len, G_COLOR_PITCH, 0x20)) {
        return fb(17);
    }
    if has_walls {
        for (i, ci) in cols[..num_cols].iter().enumerate() {
            if ci.wall_cur_start >= ci.wall_cur_end {
                continue;
            }
            let len_i = ci.wall_cur_end - ci.wall_cur_start;
            if !range_disjoint_fixed(dc_range, ci.wall_cur_start, len_i)
                || !range_disjoint_fixed(dz_range, ci.wall_cur_start, len_i)
                || !disjoint(ci.wall_cur_start, len_i, this, 0x380)
                || !disjoint(ci.wall_cur_start, len_i, G_COLOR_PITCH, 0x20)
            {
                return fb(17);
            }
            if !range_disjoint_fixed(floor_tex_rows_range, ci.wall_cur_start, len_i)
                || unsafe {
                    !floor_tex_data_disjoint(
                        &tex_row_cache,
                        vi_min,
                        vi_max,
                        floor_u_lo_b,
                        floor_u_span_b,
                        floor_tex_data_range,
                        ci.wall_cur_start,
                        len_i,
                    )
                }
            {
                return fb(15);
            }
            if !range_disjoint_fixed(wall_tex_rows_range, ci.wall_cur_start, len_i)
                || unsafe {
                    !wall_tex_px_disjoint(
                        base,
                        &cols[..num_cols],
                        tex_rows_0,
                        tex_u_max,
                        tex_v_max,
                        wall_tex_px_range,
                        ci.wall_cur_start,
                        len_i,
                    )
                }
            {
                return fb(16);
            }
            for (j, cj) in cols[..num_cols].iter().enumerate() {
                if i == j {
                    continue;
                }
                if cj.wall_begin < cj.wall_end
                    && !disjoint(ci.wall_cur_start, len_i, cj.wall_begin, cj.wall_end - cj.wall_begin)
                {
                    return fb(17);
                }
            }
        }
    }

    // Single-pass validated tile execution (exact column order: IsoUvSpan -> IsoFloorSpan -> IsoWallCols).
    let z_wall_bytes = z_wall_u16.to_le_bytes();
    let cp_u = color_pitch as u32;
    let zp_u = z_pitch as u32;

    if crate::iso_parallel::is_parallel_iso_enabled() && !has_walls {
        // 1. When `!has_walls`, `IsoUvSpan` only resets `list[+0x0c/+0x10]` when `clipped` (~0.5 us),
        //    leaving ~95% of the tile time in pure floor pixel + Z writes. Collect exact
        //    [y_min, y_max) and [x_min, x_max_end) bounds for horizontal-band splitting.
        let mut y_min = i32::MAX;
        let mut y_max = i32::MIN;
        let mut x_min = i32::MAX;
        let mut x_max_end = i32::MIN;
        let mut work_px = 0u64;

        unsafe {
            for c in &cols[..num_cols] {
                if clipped {
                    let list_ptr = this.wrapping_add(0xe0 + u32::from(c.col_idx) * 20);
                    let end_p = read_u32_le(base, list_ptr + 0x04);
                    write_u32_le(base, list_ptr + 0x0c, end_p);
                    write_u32_le(base, list_ptr + 0x10, end_p);
                }
                if c.h_draw > 0 {
                    y_min = y_min.min(c.y_draw);
                    y_max = y_max.max(c.y_draw.saturating_add(c.h_draw));
                    x_min = x_min.min(c.x);
                    x_max_end = x_max_end.max(c.x.saturating_add(4));
                    work_px += (c.h_draw as u64) * 4;
                }
            }
        }

        let max_bands = crate::iso_parallel::pool_max_bands();
        let span_rows = if y_max > y_min {
            y_max.saturating_sub(y_min)
        } else {
            0
        };
        let row_span_bytes = if x_max_end > x_min {
            (i64::from(x_max_end) - i64::from(x_min)) * 2
        } else {
            0
        };
        let row_disjoint = color_pitch > 0
            && z_pitch > 0
            && row_span_bytes <= i64::from(color_pitch.min(z_pitch));

        let cols_slice = &cols[..num_cols];
        let base_ptr = crate::iso_parallel::SendSyncPtr(base);
        let run_band = |band_y0: i32, band_y1: i32| {
            let b = base_ptr.as_ptr();
            unsafe {
                for c in cols_slice {
                    // IsoFloorSpan (`0x49db98`) clipped to [band_y0, band_y1).
                    if c.h_draw > 0 {
                        let col_y0 = c.y_draw;
                        let col_y1 = c.y_draw.wrapping_add(c.h_draw);
                        let y0 = col_y0.max(band_y0);
                        let y1 = col_y1.min(band_y1);
                        if y0 < y1 {
                            let dy = y0.wrapping_sub(col_y0);
                            let mut u_cur = c.u_draw.wrapping_add(c.u_step.wrapping_mul(dy));
                            let mut v_cur = c.v_draw.wrapping_add(c.v_step.wrapping_mul(dy));
                            let u_step = c.u_step;
                            let v_step = c.v_step;
                            let mut parity =
                                c.y_draw.wrapping_add(c.h_draw).wrapping_add(dy) & 1;
                            let mut dc = color_base
                                .wrapping_add((y0.wrapping_mul(color_pitch)) as u32)
                                .wrapping_add((c.x.wrapping_mul(2)) as u32);
                            let mut dz = z_base
                                .wrapping_add((y0.wrapping_mul(z_pitch)) as u32)
                                .wrapping_add((c.x.wrapping_mul(2)) as u32);

                            for _ in 0..((y1 - y0) as u32) {
                                let ui = u_cur >> 8;
                                let vi = v_cur >> 8;
                                u_cur = u_cur.wrapping_add(u_step);
                                v_cur = v_cur.wrapping_add(v_step);
                                let row = *tex_row_cache.get_unchecked(vi as usize);
                                let tex_addr = row.wrapping_add(((parity + ui * 2) as u32) << 3);
                                std::ptr::copy_nonoverlapping(
                                    b.add(tex_addr as usize),
                                    b.add(dc as usize),
                                    8,
                                );
                                write_u32_le(b, dz, z0);
                                write_u32_le(b, dz.wrapping_add(4), z1);
                                parity ^= 1;
                                dc = dc.wrapping_add(cp_u);
                                dz = dz.wrapping_add(zp_u);
                            }
                        }
                    }
                }
            }
        };

        if max_bands >= 2 && span_rows >= 12 && work_px >= 1024 && row_disjoint {
            let active_bands = ((span_rows / 4) as usize).clamp(2, max_bands);
            crate::iso_parallel::record_floor_parallel();
            crate::iso_parallel::dispatch_bands(active_bands, &|band_idx| {
                let (by0, by1) =
                    crate::iso_parallel::band_range_i32(y_min, y_max, active_bands, band_idx);
                run_band(by0, by1);
            });
        } else {
            crate::iso_parallel::record_small_fallback();
            if y_max > y_min {
                run_band(y_min, y_max);
            }
        }
    } else {
        unsafe {
            for c in &cols[..num_cols] {
                let list_ptr = this.wrapping_add(0xe0 + u32::from(c.col_idx) * 20);

                // 1. IsoUvSpan (`0x49d914`): updates `list[+0x0c/+0x10]` and wall entry structs.
                if has_walls {
                    if c.span_h > 0 {
                        write_u32_le(base, list_ptr + 0x0c, c.wall_cur_start);
                        write_u32_le(base, list_ptr + 0x10, c.wall_cur_end);
                        if c.wall_cur_start != c.wall_cur_end {
                            let span_f = f64::from(c.span_h);
                            let mut cur = c.wall_cur_start;
                            while cur < c.wall_cur_end {
                                let entry_x =
                                    (read_u32_le(base, cur + 0x0c) as i32).wrapping_add(c.x);
                                write_u32_le(base, cur + 0x1c, entry_x as u32);
                                let t_f32 = read_f32_bits(base, cur + 0x10);
                                let dy_e = ((span_f * f64::from(t_f32)) as i64) as i32;
                                write_u32_le(
                                    base,
                                    cur + 0x18,
                                    dy_e.wrapping_add(c.y_unclipped) as u32,
                                );
                                let mut entry_h = read_u32_le(base, cur + 0x08) as i32;
                                if dec_wall_h != 0 {
                                    entry_h = entry_h.wrapping_sub(1);
                                    if entry_h == 0 {
                                        entry_h = 1;
                                    }
                                }
                                write_u32_le(base, cur + 0x24, entry_h as u32);
                                let mut u_idx = (c.u_val.wrapping_add(c.u_step.wrapping_mul(dy_e))
                                    >> 8)
                                    .wrapping_add(read_u32_le(base, cur + 0x14) as i32);
                                if u_idx < 0 {
                                    u_idx = 0;
                                } else if u_idx >= tex_u_max {
                                    u_idx = tex_u_max - 1;
                                }
                                let mut v_idx =
                                    c.v_val.wrapping_add(c.v_step.wrapping_mul(dy_e)) >> 8;
                                if v_idx < 0 {
                                    v_idx = 0;
                                } else if v_idx >= tex_v_max {
                                    v_idx = tex_v_max - 1;
                                }
                                let row =
                                    read_u32_le(base, tex_rows_0.wrapping_add((v_idx as u32) << 2));
                                let px = read_u16_le(base, row.wrapping_add((u_idx as u32) << 4));
                                write_u16_le(base, cur + 0x20, px);
                                cur += 40;
                            }
                        }
                    } else {
                        let end_p = read_u32_le(base, list_ptr + 0x04);
                        write_u32_le(base, list_ptr + 0x0c, end_p);
                        write_u32_le(base, list_ptr + 0x10, end_p);
                    }
                } else if clipped {
                    // In `0x49dc44`, `0x49d914` is still called when `[this+0x370] == 0` and resets cur_start/end.
                    let end_p = read_u32_le(base, list_ptr + 0x04);
                    write_u32_le(base, list_ptr + 0x0c, end_p);
                    write_u32_le(base, list_ptr + 0x10, end_p);
                }

                // 2. IsoFloorSpan (`0x49db98`): single-pass 4-pixel RGB565 + 8-byte Z fill.
                if c.h_draw > 0 {
                    let mut u_cur = c.u_draw;
                    let mut v_cur = c.v_draw;
                    let u_step = c.u_step;
                    let v_step = c.v_step;
                    let mut parity = c.y_draw.wrapping_add(c.h_draw) & 1;
                    let mut dc = color_base
                        .wrapping_add((c.y_draw.wrapping_mul(color_pitch)) as u32)
                        .wrapping_add((c.x.wrapping_mul(2)) as u32);
                    let mut dz = z_base
                        .wrapping_add((c.y_draw.wrapping_mul(z_pitch)) as u32)
                        .wrapping_add((c.x.wrapping_mul(2)) as u32);

                    for _ in 0..(c.h_draw as u32) {
                        let ui = u_cur >> 8;
                        let vi = v_cur >> 8;
                        u_cur = u_cur.wrapping_add(u_step);
                        v_cur = v_cur.wrapping_add(v_step);
                        let row = *tex_row_cache.get_unchecked(vi as usize);
                        let tex_addr = row.wrapping_add(((parity + ui * 2) as u32) << 3);
                        std::ptr::copy_nonoverlapping(
                            base.add(tex_addr as usize),
                            base.add(dc as usize),
                            8,
                        );
                        write_u32_le(base, dz, z0);
                        write_u32_le(base, dz.wrapping_add(4), z1);
                        parity ^= 1;
                        dc = dc.wrapping_add(cp_u);
                        dz = dz.wrapping_add(zp_u);
                    }
                }

                // 3. IsoWallCols (`0x49da72`): vertical wall color + Z columns drawn over floor.
                if has_walls && !use_alt && c.span_h > 0 && c.wall_cur_start != c.wall_cur_end {
                    let mut cur = c.wall_cur_start;
                    while cur < c.wall_cur_end {
                        let y_bot = read_u32_le(base, cur + 0x18) as i32;
                        let x = read_u32_le(base, cur + 0x1c) as i32;
                        let color = (read_u16_le(base, cur + 0x20) as u16).to_le_bytes();
                        let h = read_u32_le(base, cur + 0x24) as i32;
                        let (y_start, mut count) = if clipped {
                            let y_top = y_bot.wrapping_sub(h).wrapping_add(1);
                            if x < 0
                                || x >= clip_x_max
                                || y_bot < clip_y_min
                                || y_top >= clip_y_max
                            {
                                cur += 40;
                                continue;
                            }
                            let y0 = y_top.max(clip_y_min);
                            let y1 = y_bot.min(clip_y_max - 1);
                            if y1 < y0 {
                                cur += 40;
                                continue;
                            }
                            (y1, (y1 - y0 + 1) as u32)
                        } else {
                            if h <= 0 {
                                cur += 40;
                                continue;
                            }
                            (y_bot, h as u32)
                        };
                        let mut c_addr = color_base
                            .wrapping_add((y_start as u32).wrapping_mul(cp_u))
                            .wrapping_add((x as u32) << 1);
                        let mut z_addr = z_base
                            .wrapping_add((y_start as u32).wrapping_mul(zp_u))
                            .wrapping_add((x as u32) << 1);
                        while count > 0 {
                            let cp = base.add(c_addr as usize);
                            *cp = color[0];
                            *cp.add(1) = color[1];
                            let zp = base.add(z_addr as usize);
                            *zp = z_wall_bytes[0];
                            *zp.add(1) = z_wall_bytes[1];
                            count -= 1;
                            if count > 0 {
                                c_addr = c_addr.wrapping_sub(cp_u);
                                z_addr = z_addr.wrapping_sub(zp_u);
                            }
                        }
                        cur += 40;
                    }
                }
            }
        }
    }

    if clipped {
        FLOOR_CLIP_OK.fetch_add(1, Ordering::Relaxed);
    } else {
        FLOOR_UNCLIP_OK.fetch_add(1, Ordering::Relaxed);
    }
    set_reg(caller, ACTUAL_RETURN, ret_addr);
    set_reg(caller, ESP, esp.wrapping_add(0x14));
    1
}

/// Pure inner worker for `op = 45` (`0x49a47f -> 0x49a58b`).
/// Returns `false` with zero mutation if bounds or float-constant magnitude guards fail.
#[inline]
unsafe fn alpha_blend_lut_init_inner(base: *mut u8, mem_len: usize) -> bool {
    const C_HALF_VA: u32 = 0x666578;
    const C_INV512_VA: u32 = 0x6682d4;
    const C_INV255_VA: u32 = 0x6682d8;
    const INIT_FLAG_VA: u32 = 0x6ede64;

    if !within(C_HALF_VA, 4, mem_len)
        || !within(C_INV512_VA, 8, mem_len)
        || !within(BLEND, 32768, mem_len)
        || !within(INIT_FLAG_VA, 1, mem_len)
    {
        return false;
    }

    let c_half = f64::from(read_f32_bits(base, C_HALF_VA));
    let c_inv512 = f64::from(read_f32_bits(base, C_INV512_VA));
    let c_inv255 = f64::from(read_f32_bits(base, C_INV255_VA));
    // Bound constant magnitudes so every intermediate `(v as i64)` stays strictly inside
    // `[-2^50, +2^50]` and matches x86 `_ftol` (`0x63604c`) without i64 saturation divergence.
    if !c_half.is_finite()
        || !c_inv512.is_finite()
        || !c_inv255.is_finite()
        || c_half.abs() > 1e6
        || c_inv512.abs() > 1e6
        || c_inv255.abs() > 1e6
    {
        return false;
    }

    let mut av_scaled = [0.0f64; 256];
    for (i, slot) in av_scaled.iter_mut().enumerate() {
        *slot = (i as f64) * c_inv255;
    }

    *base.add(INIT_FLAG_VA as usize) = 1;
    let out_ptr = base.add(BLEND as usize);
    for d in 0usize..32 {
        let d8 = d << 3;
        for s in 0usize..32 {
            let s8 = s << 3;
            for a in 0usize..32 {
                let a8 = a << 3;
                let mut sum = 0.0f64;
                for di in 0usize..8 {
                    let dv = (d8 + di) as i32;
                    let f_dv = f64::from(dv);
                    for si in 0usize..8 {
                        let sv = (s8 + si) as i32;
                        let f_diff = f64::from(sv - dv);
                        for ai in 0usize..8 {
                            let v = av_scaled[a8 + ai] * f_diff + f_dv + c_half;
                            let iv = ((v as i64) as u8) as i32;
                            sum += f64::from(iv);
                        }
                    }
                }
                let out_i = ((sum * c_inv512 + c_half) as i64) as i32;
                let idx = ((a * 32 + s) << 5) + d;
                *out_ptr.add(idx) = (out_i >> 3) as u8;
            }
        }
    }
    true
}

/// `op = 45`: Mid-function block-jump `0x49a47f -> 0x49a58b` inside `0x49a42a`.
/// One-time cold-boot initializer for the `32×32×32` (`32,768`-byte) RGB565 alpha-blend LUT at
/// `0x6e5e5c` (`g_alphaBlendLut`) and init flag `[0x6ede64] = 1`.
/// Eliminates `16,777,216` inner x87+`_ftol` iterations (`~13s` / `4.76%` of cold-boot profile).
fn alpha_blend_lut_init<H: KernelHost>(caller: &mut H) -> i32 {
    let data = caller.k_mem_mut();
    let mem_len = data.len();
    let ok = unsafe { alpha_blend_lut_init_inner(data.as_mut_ptr(), mem_len) };
    if !ok {
        BLEND_LUT_FB.fetch_add(1, Ordering::Relaxed);
        return 0;
    }
    BLEND_LUT_OK.fetch_add(1, Ordering::Relaxed);
    1
}

#[cfg(test)]
mod tests {
    use super::*;

    fn put_u32(mem: &mut [u8], addr: usize, v: u32) {
        mem[addr..addr + 4].copy_from_slice(&v.to_le_bytes());
    }

    fn put_f32(mem: &mut [u8], addr: usize, v: f32) {
        mem[addr..addr + 4].copy_from_slice(&v.to_le_bytes());
    }

    fn get_f32(mem: &[u8], addr: usize) -> f32 {
        f32::from_le_bytes(mem[addr..addr + 4].try_into().unwrap())
    }

    #[test]
    fn cache_gc_predicate_matches_0x5979d5_all_branches() {
        let mut mem = vec![0u8; 0x200];
        let obj = 0x40usize;
        // Set up an evictable object:
        // [obj]=1, byte[obj+0x7c]=0, [obj+0x78]=1000, [obj+0x6c]=0x10, [obj+0x70]=0x13 (diff=3, & ~3 == 0)
        put_u32(&mut mem, obj, 1);
        mem[obj + 0x7c] = 0;
        put_u32(&mut mem, obj + 0x78, 1000);
        put_u32(&mut mem, obj + 0x6c, 0x10);
        put_u32(&mut mem, obj + 0x70, 0x13);

        unsafe {
            // 1000 + 500 < 1501 => true
            assert!(cache_gc_should_evict(mem.as_ptr(), mem.len(), obj as u32, 500, 1501));
            // Exact boundary: 1000 + 500 == 1500 (jae -> false)
            assert!(!cache_gc_should_evict(mem.as_ptr(), mem.len(), obj as u32, 500, 1500));
            // Unsigned wraparound: ts=0xffff_ff00, timeout=0x200 -> 0x100 < 0x101 => true
            put_u32(&mut mem, obj + 0x78, 0xffff_ff00);
            assert!(cache_gc_should_evict(mem.as_ptr(), mem.len(), obj as u32, 0x200, 0x101));
            put_u32(&mut mem, obj + 0x78, 1000);

            // diff == 4 => (diff & 0xffff_fffc) != 0 => false
            put_u32(&mut mem, obj + 0x70, 0x14);
            assert!(!cache_gc_should_evict(mem.as_ptr(), mem.len(), obj as u32, 500, 2000));
            put_u32(&mut mem, obj + 0x70, 0x10);

            // byte[obj+0x7c] != 0 => false
            mem[obj + 0x7c] = 1;
            assert!(!cache_gc_should_evict(mem.as_ptr(), mem.len(), obj as u32, 500, 2000));
            mem[obj + 0x7c] = 0;

            // [obj] != 1 => false
            put_u32(&mut mem, obj, 2);
            assert!(!cache_gc_should_evict(mem.as_ptr(), mem.len(), obj as u32, 500, 2000));
            put_u32(&mut mem, obj, 1);

            // ts == 0 => false
            put_u32(&mut mem, obj + 0x78, 0);
            assert!(!cache_gc_should_evict(mem.as_ptr(), mem.len(), obj as u32, 500, 2000));

            // OOB obj => yields (returns true)
            assert!(cache_gc_should_evict(mem.as_ptr(), mem.len(), 0x1e0, 500, 2000));
            // Null obj => false
            assert!(!cache_gc_should_evict(mem.as_ptr(), mem.len(), 0, 500, 2000));
        }
    }

    #[test]
    fn pacode_mat3x3_handles_interleaved_and_inplace_buffers() {
        let mut mem = vec![0u8; 0x200];
        let mat = 0x00usize; // 36 bytes
        let trans = 0x30usize; // 12 bytes
        let verts = 0x60usize; // 3 interleaved vertices, stride=32: pos at +0, tpos at +12

        // Matrix = 2*I, translation = (10, 20, 30)
        let m = [2.0f32, 0.0, 0.0, 0.0, 2.0, 0.0, 0.0, 0.0, 2.0];
        for (i, &v) in m.iter().enumerate() {
            put_f32(&mut mem, mat + i * 4, v);
        }
        put_f32(&mut mem, trans, 10.0);
        put_f32(&mut mem, trans + 4, 20.0);
        put_f32(&mut mem, trans + 8, 30.0);

        for i in 0..3 {
            let base = verts + i * 32;
            put_f32(&mut mem, base, (i as f32) + 1.0);
            put_f32(&mut mem, base + 4, (i as f32) + 2.0);
            put_f32(&mut mem, base + 8, (i as f32) + 3.0);
        }

        // Interleaved: src = verts + 0, dst = verts + 12, stride = 32 (plane_bounds overlap!)
        let ok = unsafe {
            pacode_mat3x3_inner(
                mem.as_mut_ptr(),
                mem.len(),
                verts as u32,
                (verts + 12) as u32,
                mat as u32,
                trans as u32,
                3,
                32,
                32,
            )
        };
        assert!(ok, "interleaved vertex buffer must not fallback");
        for i in 0..3 {
            let dst = verts + i * 32 + 12;
            assert_eq!(get_f32(&mem, dst), 2.0 * ((i as f32) + 1.0) + 10.0);
            assert_eq!(get_f32(&mem, dst + 4), 2.0 * ((i as f32) + 2.0) + 20.0);
            assert_eq!(get_f32(&mem, dst + 8), 2.0 * ((i as f32) + 3.0) + 30.0);
        }

        // Overlapping matrix must still reject (return false).
        let bad = unsafe {
            pacode_mat3x3_inner(
                mem.as_mut_ptr(),
                mem.len(),
                verts as u32,
                (mat + 8) as u32,
                mat as u32,
                trans as u32,
                2,
                32,
                32,
            )
        };
        assert!(!bad, "dst overlapping matrix must fallback");
    }

    fn put_u16(mem: &mut [u8], addr: usize, v: u16) {
        mem[addr..addr + 2].copy_from_slice(&v.to_le_bytes());
    }

    fn get_u16(mem: &[u8], addr: usize) -> u16 {
        u16::from_le_bytes(mem[addr..addr + 2].try_into().unwrap())
    }

    #[test]
    fn iso_z_mask_span_matches_0x4c4bbf() {
        let mut mem = vec![0u8; 0x400];
        let mask = 0x00usize;
        let dst_z = 0x40usize;
        let src_z = 0x80usize;
        let dst_c = 0xc0usize;
        let src_c = 0x100usize;

        // 18 pixels: 0..16 masked (0xff) to exercise NEON skip; px 16 Z-pass; px 17 Z-fail.
        for i in 0..16 {
            mem[mask + i] = 0xff;
            put_u16(&mut mem, dst_c + i * 2, 0x1111);
            put_u16(&mut mem, src_c + i * 2, 0x9999);
        }
        // px 16: mask=0, src_z=100, bias=10 -> z_test=110 <= dst_z(109)+1=110 -> WRITE
        mem[mask + 16] = 0;
        put_u16(&mut mem, src_z + 16 * 2, 100);
        put_u16(&mut mem, dst_z + 16 * 2, 109);
        put_u16(&mut mem, src_c + 16 * 2, 0xabcd);
        put_u16(&mut mem, dst_c + 16 * 2, 0x2222);

        // px 17: mask=0, src_z=100, bias=10 -> z_test=110 > dst_z(108)+1=109 -> MASK ONLY
        mem[mask + 17] = 0;
        put_u16(&mut mem, src_z + 17 * 2, 100);
        put_u16(&mut mem, dst_z + 17 * 2, 108);
        put_u16(&mut mem, src_c + 17 * 2, 0xdead);
        put_u16(&mut mem, dst_c + 17 * 2, 0x3333);

        let ok = unsafe {
            iso_z_mask_span_inner(
                mem.as_mut_ptr(),
                mem.len(),
                mask as u32,
                dst_z as u32,
                src_z as u32,
                dst_c as u32,
                src_c as u32,
                18,
                10,
            )
        };
        assert!(ok);
        for i in 0..16 {
            assert_eq!(get_u16(&mem, dst_c + i * 2), 0x1111);
        }
        assert_eq!(mem[mask + 16], 0xff);
        assert_eq!(get_u16(&mem, dst_z + 16 * 2), 110);
        assert_eq!(get_u16(&mem, dst_c + 16 * 2), 0xabcd);
        assert_eq!(mem[mask + 17], 0xff);
        assert_eq!(get_u16(&mem, dst_z + 17 * 2), 108);
        assert_eq!(get_u16(&mem, dst_c + 17 * 2), 0x3333);

        // 34 pixels: 0..16 all-0xff (NEON skip), 16..32 mixed (NEON non-skip), 32..34 scalar tail.
        let mut mem2 = vec![0u8; 0x600];
        let (m2, dz2, sz2, dc2, sc2) = (0x00usize, 0x80usize, 0x100usize, 0x180usize, 0x200usize);
        for i in 0..34 {
            mem2[m2 + i] = if i < 16 || (i >= 16 && i < 32 && i != 20) { 0xff } else { 0x00 };
            put_u16(&mut mem2, sz2 + i * 2, 50);
            put_u16(&mut mem2, dz2 + i * 2, 60);
            put_u16(&mut mem2, sc2 + i * 2, 0x4242);
            put_u16(&mut mem2, dc2 + i * 2, 0x1010);
        }
        let ok2 = unsafe {
            iso_z_mask_span_inner(
                mem2.as_mut_ptr(),
                mem2.len(),
                m2 as u32,
                dz2 as u32,
                sz2 as u32,
                dc2 as u32,
                sc2 as u32,
                34,
                5,
            )
        };
        assert!(ok2);
        for i in 0..34 {
            assert_eq!(mem2[m2 + i], 0xff);
            if i == 20 || i >= 32 {
                assert_eq!(get_u16(&mem2, dz2 + i * 2), 55);
                assert_eq!(get_u16(&mem2, dc2 + i * 2), 0x4242);
            } else {
                assert_eq!(get_u16(&mem2, dz2 + i * 2), 60);
                assert_eq!(get_u16(&mem2, dc2 + i * 2), 0x1010);
            }
        }
    }

    #[test]
    fn iso_shadow_span_clips_and_applies_lut() {
        let mut mem = vec![0u8; 0x2000];
        let lut = 0x200usize;
        let sh = 0x00usize;
        let dc = 0x40usize;
        let dz = 0x80usize;

        // Seed LUT for shade bucket s = (0x80 >> 3) = 16:
        // pixel 0xf81f -> R=31, G=0, B=31 -> map to R_out=0x7800, G_out=0x03e0, B_out=0x000f -> 0x7bef
        let s = 16usize;
        mem[lut + 0x0000 + (s << 5) + 31] = 5; // B -> idx 5
        mem[lut + 0x0400 + (s << 6) + 0] = 6; // G -> idx 6
        mem[lut + 0x0c00 + (s << 5) + 31] = 7; // R -> idx 7
        mem[lut + 0x1000 + 5] = 0x000f;
        put_u16(&mut mem, lut + 0x1020 + 6 * 2, 0x03e0);
        put_u16(&mut mem, lut + 0x10a0 + 7 * 2, 0x7800);

        // 4 pixels starting at x=8, clip=[9, 11): only x=9 (i=1) and x=10 (i=2) are visible.
        // i=1: alpha=0x80, dz=50 >= 40 -> shaded to 0x7bef
        // i=2: alpha=0xf8 -> transparent skip, stays 0xf81f
        for i in 0..4 {
            mem[sh + i] = 0x80;
            put_u16(&mut mem, dc + i * 2, 0xf81f);
            put_u16(&mut mem, dz + i * 2, 50);
        }
        mem[sh + 2] = 0xf8;

        let ok = unsafe {
            iso_shadow_span_inner(
                mem.as_mut_ptr(),
                mem.len(),
                sh as u32,
                dc as u32,
                dz as u32,
                8,
                4,
                9,
                11,
                0,
                40,
                lut as u32,
                2,
            )
        };
        assert!(ok);
        assert_eq!(get_u16(&mem, dc + 0), 0xf81f); // clipped left
        assert_eq!(get_u16(&mem, dc + 2), 0x7bef); // shaded
        assert_eq!(get_u16(&mem, dc + 4), 0xf81f); // transparent
        assert_eq!(get_u16(&mem, dc + 6), 0xf81f); // clipped right

        // g_shift == 32 wraps via `& 31` to 0 (< 2) and must be rejected so g_tbl cannot OOB.
        let bad_shift = unsafe {
            iso_shadow_span_inner(
                mem.as_mut_ptr(),
                mem.len(),
                sh as u32,
                dc as u32,
                dz as u32,
                8,
                4,
                8,
                12,
                0,
                40,
                lut as u32,
                32,
            )
        };
        assert!(!bad_shift);

        // 34-pixel span exercising NEON all-transparent skip (0..16), NEON mixed (16..32), and tail (32..34).
        let sh2 = 0x00usize;
        let dc2 = 0x40usize;
        let dz2 = 0xc0usize;
        for i in 0..34 {
            mem[sh2 + i] = if i < 16 || (i >= 16 && i < 32 && i != 19) { 0xf8 } else { 0x80 };
            put_u16(&mut mem, dc2 + i * 2, 0xf81f);
            put_u16(&mut mem, dz2 + i * 2, 50);
        }
        let ok34 = unsafe {
            iso_shadow_span_inner(
                mem.as_mut_ptr(),
                mem.len(),
                sh2 as u32,
                dc2 as u32,
                dz2 as u32,
                0,
                34,
                0,
                34,
                0,
                40,
                lut as u32,
                2,
            )
        };
        assert!(ok34);
        for i in 0..34 {
            let expected = if i == 19 || i >= 32 { 0x7bef } else { 0xf81f };
            assert_eq!(get_u16(&mem, dc2 + i * 2), expected, "px {i}");
        }
    }

    #[test]
    fn ea_xa_step_mono_decodes_and_detects_refill() {
        let mut mem = vec![0u8; 0x2000];
        let this = 0x100usize;
        let coef = 0x1200usize;
        let magic = 0x1700usize;

        // Magic f64 = 0x43300000_80000000 (4503601774854144.0)
        let magic_bits: u64 = 0x4330_0000_8000_0000;
        mem[magic..magic + 8].copy_from_slice(&magic_bits.to_le_bytes());

        // coef_idx=1: c1 = 0.5, c2 = -0.25
        put_f32(&mut mem, coef + 4, 0.5);
        put_f32(&mut mem, coef + 0x10 + 4, -0.25);
        // shift=2: nib0=3 -> delta=100.0, nib1=5 -> delta=-40.0
        put_f32(&mut mem, coef + 0x20 + ((2 << 4) + 3) * 4, 100.0);
        put_f32(&mut mem, coef + 0x20 + ((2 << 4) + 5) * 4, -40.0);

        // Stream bytes at this + 4: hdr = (1 << 4) | 2 = 0x12, data = (3 << 4) | 5 = 0x35
        mem[this + 4] = 0x12;
        mem[this + 5] = 0x35;
        put_u32(&mut mem, this + 0xf04, 0); // pos = 0
        put_u32(&mut mem, this + 0xf08, 0); // rem_pairs = 0 (reads header)
        put_u32(&mut mem, this + 0xf20, 200u32); // prev0 = 200
        put_u32(&mut mem, this + 0xf24, 40u32); // prev1 = 40

        // Expected:
        // s0 = round((40 * -0.25 + 100.0) + (200 * 0.5)) = round(90 + 100) = 190
        // s1 = round((190 * 0.5 + -40.0) + (200 * -0.25)) = round(55 - 50) = 5
        let res = unsafe {
            ea_xa_step_mono_inner(
                mem.as_mut_ptr(),
                mem.len(),
                this as u32,
                coef as u32,
                magic as u32,
            )
        };
        assert_eq!(res, Some((190u16, 5u16)));
        assert_eq!(u32::from_le_bytes(mem[this + 0xf04..this + 0xf08].try_into().unwrap()), 2);
        assert_eq!(u32::from_le_bytes(mem[this + 0xf08..this + 0xf0c].try_into().unwrap()), 13);

        // Refill boundary (pos == 0xf00) must return None so Wasm calls 0x5fc3af.
        put_u32(&mut mem, this + 0xf04, 0xf00);
        let refill = unsafe {
            ea_xa_step_mono_inner(
                mem.as_mut_ptr(),
                mem.len(),
                this as u32,
                coef as u32,
                magic as u32,
            )
        };
        assert_eq!(refill, None);
    }

    #[test]
    fn vertex_aabb_expands_and_rejects_nan() {
        let mut mem = vec![0u8; 0x200];
        let aabb = 0x00usize;
        let verts = 0x40usize;

        for (i, v) in [0.0f32, 0.0, 0.0, 1.0, 1.0, 1.0].iter().enumerate() {
            put_f32(&mut mem, aabb + i * 4, *v);
        }
        let pts = [
            [0.5f32, 0.5, 0.5],
            [-2.0, 0.2, 0.3],
            [0.1, 3.5, 0.4],
            [0.2, 0.3, -4.5],
            [5.0, -1.0, 2.0],
        ];
        for (i, p) in pts.iter().enumerate() {
            put_f32(&mut mem, verts + i * 12, p[0]);
            put_f32(&mut mem, verts + i * 12 + 4, p[1]);
            put_f32(&mut mem, verts + i * 12 + 8, p[2]);
        }

        let changed = unsafe { vertex_aabb_inner(mem.as_mut_ptr(), mem.len(), aabb as u32, verts as u32, 5) };
        assert_eq!(changed, Some(true));
        assert_eq!(get_f32(&mem, aabb), -2.0);
        assert_eq!(get_f32(&mem, aabb + 4), -1.0);
        assert_eq!(get_f32(&mem, aabb + 8), -4.5);
        assert_eq!(get_f32(&mem, aabb + 12), 5.0);
        assert_eq!(get_f32(&mem, aabb + 16), 3.5);
        assert_eq!(get_f32(&mem, aabb + 20), 2.0);

        // Second pass with same vertices must return Some(false).
        let changed2 = unsafe { vertex_aabb_inner(mem.as_mut_ptr(), mem.len(), aabb as u32, verts as u32, 5) };
        assert_eq!(changed2, Some(false));

        // NaN vertex in NEON block (i=2) must return None (fallback).
        put_f32(&mut mem, verts + 24, f32::NAN);
        let nan_res = unsafe { vertex_aabb_inner(mem.as_mut_ptr(), mem.len(), aabb as u32, verts as u32, 5) };
        assert_eq!(nan_res, None);

        // Unaligned verts_ptr (offset +2) must succeed safely via scalar path.
        let unaligned_verts = 0x42usize;
        for (i, v) in [0.0f32, 0.0, 0.0, 0.0, 0.0, 0.0].iter().enumerate() {
            put_f32(&mut mem, aabb + i * 4, *v);
        }
        for (i, p) in pts.iter().enumerate() {
            put_f32(&mut mem, unaligned_verts + i * 12, p[0]);
            put_f32(&mut mem, unaligned_verts + i * 12 + 4, p[1]);
            put_f32(&mut mem, unaligned_verts + i * 12 + 8, p[2]);
        }
        let unaligned_ok = unsafe {
            vertex_aabb_inner(mem.as_mut_ptr(), mem.len(), aabb as u32, unaligned_verts as u32, 5)
        };
        assert_eq!(unaligned_ok, Some(true));
        assert_eq!(get_f32(&mem, aabb), -2.0);
        assert_eq!(get_f32(&mem, aabb + 12), 5.0);
    }

    #[test]
    fn iso_uv_span_clamps_uv_and_dec_flag() {
        let mut mem = vec![0u8; 0x800];
        let edi = 0x000usize;
        let u_params = 0x400usize;
        let v_params = 0x410usize;
        let row_ptrs = 0x420usize;
        let row0 = 0x440usize;
        let elem = 0x500usize;

        put_u32(&mut mem, edi + 0x4c, 4); // u_max = 4
        put_u32(&mut mem, edi + 0x7c, 2); // v_max = 2
        put_u32(&mut mem, edi + 0x70, row_ptrs as u32);
        mem[edi + 0x378] = 1; // dec_flag = true

        put_u32(&mut mem, row_ptrs, row0 as u32);
        put_u32(&mut mem, row_ptrs + 4, (row0 + 0x40) as u32);
        // u=3 (clamped), v=1 (clamped) -> row1 + 3*16 = row0 + 0x40 + 0x30
        put_u16(&mut mem, row0 + 0x40 + 0x30, 0x5678);

        put_u32(&mut mem, u_params, 0);
        put_u32(&mut mem, u_params + 4, 256); // u_step = 1.0 in 8.8
        put_u32(&mut mem, v_params, 0);
        put_u32(&mut mem, v_params + 4, 256); // v_step = 1.0 in 8.8

        put_u32(&mut mem, elem + 0x08, 1); // dec -> 0 -> clamped to 1
        put_u32(&mut mem, elem + 0x0c, 10);
        put_f32(&mut mem, elem + 0x10, 2.5); // scale(2) * 2.5 = 5.0 -> dy = 5
        put_u32(&mut mem, elem + 0x14, 1); // u = 5 + 1 = 6 -> clamped to 3; v = 5 -> clamped to 1

        let res = unsafe {
            iso_uv_span_inner(
                mem.as_mut_ptr(),
                mem.len(),
                elem as u32,
                (elem + 40) as u32,
                edi as u32,
                7,
                100,
                2,
                u_params as u32,
                v_params as u32,
            )
        };
        assert_eq!(res, Ok(()));
        assert_eq!(u32::from_le_bytes(mem[elem + 0x1c..elem + 0x20].try_into().unwrap()), 17);
        assert_eq!(u32::from_le_bytes(mem[elem + 0x18..elem + 0x1c].try_into().unwrap()), 105);
        assert_eq!(u32::from_le_bytes(mem[elem + 0x24..elem + 0x28].try_into().unwrap()), 1);
        assert_eq!(get_u16(&mem, elem + 0x20), 0x5678);

        // Overlapping u_params inside elem..elem+40 must be rejected cleanly.
        let overlap_res = unsafe {
            iso_uv_span_inner(
                mem.as_mut_ptr(),
                mem.len(),
                elem as u32,
                (elem + 40) as u32,
                edi as u32,
                7,
                100,
                2,
                (elem + 0x18) as u32,
                v_params as u32,
            )
        };
        assert_eq!(overlap_res, Err(elem as u32));
    }

    #[test]
    fn entry32_vec_find_matches_and_handles_edges() {
        let mut mem = vec![0u8; 4096];
        let vec_base = 0x100usize;
        let needle = 0x200usize;
        let s_a = 0x300usize;
        let s_b = 0x320usize;
        let s_n = 0x340usize;
        mem[s_a..s_a + 4].copy_from_slice(b"abCD");
        mem[s_b..s_b + 4].copy_from_slice(b"test");
        mem[s_n..s_n + 4].copy_from_slice(b"test");

        // Entry 0: same bytes as needle ("test"), wrong tag (1 vs 7)
        put_u32(&mut mem, vec_base + 0x0c, s_b as u32);
        put_u32(&mut mem, vec_base + 0x10, (s_b + 4) as u32);
        put_u32(&mut mem, vec_base + 0x1c, 1);

        // Entry 1: different bytes ("abCD"), same tag (7)
        put_u32(&mut mem, vec_base + 0x20 + 0x0c, s_a as u32);
        put_u32(&mut mem, vec_base + 0x20 + 0x10, (s_a + 4) as u32);
        put_u32(&mut mem, vec_base + 0x20 + 0x1c, 7);

        // Entry 2: exact match ("test", tag 7)
        put_u32(&mut mem, vec_base + 0x40 + 0x0c, s_b as u32);
        put_u32(&mut mem, vec_base + 0x40 + 0x10, (s_b + 4) as u32);
        put_u32(&mut mem, vec_base + 0x40 + 0x1c, 7);

        // Needle: ("test", tag 7)
        put_u32(&mut mem, needle + 0x0c, s_n as u32);
        put_u32(&mut mem, needle + 0x10, (s_n + 4) as u32);
        put_u32(&mut mem, needle + 0x1c, 7);

        let end = (vec_base + 0x60) as u32;
        let found = unsafe {
            entry32_vec_find_inner(mem.as_ptr(), mem.len(), vec_base as u32, end, needle as u32)
        };
        assert_eq!(found, Some((vec_base + 0x40) as u32));

        // Non-matching tag -> returns end
        put_u32(&mut mem, needle + 0x1c, 99);
        let not_found = unsafe {
            entry32_vec_find_inner(mem.as_ptr(), mem.len(), vec_base as u32, end, needle as u32)
        };
        assert_eq!(not_found, Some(end));

        // Empty range -> returns end
        let empty = unsafe {
            entry32_vec_find_inner(mem.as_ptr(), mem.len(), end, end, needle as u32)
        };
        assert_eq!(empty, Some(end));

        // Unaligned span -> fallback (None)
        let bad = unsafe {
            entry32_vec_find_inner(mem.as_ptr(), mem.len(), vec_base as u32, end + 4, needle as u32)
        };
        assert_eq!(bad, None);
    }

    #[test]
    fn trie_string_match_backtracks_case_insensitive_and_wildcard() {
        let mut mem = vec![0u8; 4096];
        let this_ptr = 0x100usize;
        let str_obj = 0x120usize;
        let nodes = 0x200usize;
        let pool = 0x300usize;
        let input = 0x400usize;

        // Pool strings: "fo" @0 (len 2), "o" @2 (len 1), "obar" @2 (len 4)
        mem[pool..pool + 6].copy_from_slice(b"foobar");
        // Input: "FoOBaR!" (len 7)
        mem[input..input + 7].copy_from_slice(b"FoOBaR!");

        // Node 0: literal "fo", children = (1, 2)
        put_u32(&mut mem, nodes + 0, 0);
        put_u32(&mut mem, nodes + 4, 2);
        put_u32(&mut mem, nodes + 8, 0);
        put_u32(&mut mem, nodes + 12, 1);
        put_u32(&mut mem, nodes + 16, 2);

        // Node 1: literal "o", leaf (-1) -> match len 3
        put_u32(&mut mem, nodes + 20, 2);
        put_u32(&mut mem, nodes + 24, 1);
        put_u32(&mut mem, nodes + 28, 1);
        put_u32(&mut mem, nodes + 32, u32::MAX);
        put_u32(&mut mem, nodes + 36, u32::MAX);

        // Node 2: literal "obar", child0 = 3, child1 = 3 -> match len 6, then child 3
        put_u32(&mut mem, nodes + 40, 2);
        put_u32(&mut mem, nodes + 44, 4);
        put_u32(&mut mem, nodes + 48, 0);
        put_u32(&mut mem, nodes + 52, 3);
        put_u32(&mut mem, nodes + 56, 3);

        // Node 3: wildcard kind = 3 (matches 3-2 = 1 char), leaf (-1) -> match len 7
        put_u32(&mut mem, nodes + 60, 0);
        put_u32(&mut mem, nodes + 64, 0);
        put_u32(&mut mem, nodes + 68, 3);
        put_u32(&mut mem, nodes + 72, u32::MAX);
        put_u32(&mut mem, nodes + 76, u32::MAX);

        put_u32(&mut mem, this_ptr, nodes as u32);
        put_u32(&mut mem, this_ptr + 4, (nodes + 80) as u32);
        put_u32(&mut mem, this_ptr + 12, pool as u32);
        put_u32(&mut mem, str_obj + 4, input as u32);

        let best = unsafe {
            trie_string_match_inner(mem.as_ptr(), mem.len(), this_ptr as u32, str_obj as u32, 7)
        };
        assert_eq!(best, Some(7));

        // Shorter input "FOO" (len 3) -> node 1 matches 3, node 2 fails -> best = 3
        let best3 = unsafe {
            trie_string_match_inner(mem.as_ptr(), mem.len(), this_ptr as u32, str_obj as u32, 3)
        };
        assert_eq!(best3, Some(3));

        // Non-matching input "xx" -> best = 0
        mem[input..input + 2].copy_from_slice(b"xx");
        let best0 = unsafe {
            trie_string_match_inner(mem.as_ptr(), mem.len(), this_ptr as u32, str_obj as u32, 2)
        };
        assert_eq!(best0, Some(0));
    }

    #[test]
    fn iso_sprite_z_blit_whole_unclipped_and_clipped() {
        let mut mem = vec![0u8; (BLEND + 32768 + 0x10000) as usize];
        let color_base = 0x1000u32;
        let z_base = 0x4000u32;
        let pal = 0x8000u32;
        let z_lut = 0x8400u32;
        let spr = 0x9000u32;

        // Fill BLEND table with simple identity-like output: out = src_chan (for testing)
        for t1 in 0..32usize {
            for a in 0..32usize {
                for b in 0..32usize {
                    let idx = ((a + (t1 << 5)) << 5) + b;
                    mem[BLEND as usize + idx] = ((a + b) >> 1) as u8;
                }
            }
        }
        // Palette & Z LUT
        put_u16(&mut mem, pal as usize + 2, 0xf800); // idx 1 = red (31,0,0)
        put_u16(&mut mem, pal as usize + 4, 0x001f); // idx 2 = blue (0,0,31)
        put_u16(&mut mem, z_lut as usize + 2, 100); // z_idx 1 = 100
        put_u16(&mut mem, z_lut as usize + 4, 500); // z_idx 2 = 500

        // Init color buffer to green (0x07e0) and Z buffer to 200
        let stride = 8u32 * 2; // 8 pixels wide
        for y in 0..4u32 {
            for x in 0..8u32 {
                put_u16(&mut mem, (color_base + y * stride + x * 2) as usize, 0x07e0);
                put_u16(&mut mem, (z_base + y * stride + x * 2) as usize, 200);
            }
        }

        // Build 6x3 SPR2 sprite:
        // Header: width=6, height=3
        put_u16(&mut mem, spr as usize, 6);
        put_u16(&mut mem, spr as usize + 2, 3);
        let mut p = (spr + 0x10) as usize;
        // Row 0: 0x0000 | 8 (row len 8: 2 hdr + 2 cmd + 4 data), opaque 2 px: (z=1(100), pal=1), (z=2(500), pal=2)
        put_u16(&mut mem, p, 0x0000 | 8);
        p += 2;
        put_u16(&mut mem, p, 0x2000 | 2);
        p += 2;
        mem[p] = 1;
        mem[p + 1] = 1;
        mem[p + 2] = 2;
        mem[p + 3] = 2;
        p += 4;
        // Row 1: 0x0000 | 10, skip 1 px (0x6001), alpha 1 px (0x4001: z=1, pal=1, alpha=16, +1 pad)
        put_u16(&mut mem, p, 0x0000 | 10);
        p += 2;
        put_u16(&mut mem, p, 0x6000 | 1);
        p += 2;
        put_u16(&mut mem, p, 0x4000 | 1);
        p += 2;
        mem[p] = 1;
        mem[p + 1] = 1;
        mem[p + 2] = 16;
        mem[p + 3] = 0; // alignment pad
        p += 4;
        // Row 2: 0x0000 | 10, opaque 3 px (z=1, pal=2)
        put_u16(&mut mem, p, 0x0000 | 10);
        p += 2;
        put_u16(&mut mem, p, 0x2000 | 3);
        p += 2;
        for _ in 0..3 {
            mem[p] = 1;
            mem[p + 1] = 2;
            p += 2;
        }
        // End of sprite
        put_u16(&mut mem, p, 0xa000);

        // 1) Unclipped blit (z_off = 50 -> z_idx 1 = 150 <= 200 passes; z_idx 2 = 550 > 200 fails)
        let ok = unsafe {
            iso_sprite_z_blit_whole_inner(
                mem.as_mut_ptr(),
                mem.len(),
                color_base,
                stride,
                z_base,
                stride,
                spr,
                pal,
                50,
                z_lut,
                None,
            )
        };
        assert!(ok);
        // Row 0 px 0: updated to red (0xf800), z=150; px 1: rejected (still 0x07e0, z=200)
        assert_eq!(get_u16(&mem, color_base as usize), 0xf800);
        assert_eq!(get_u16(&mem, z_base as usize), 150);
        assert_eq!(get_u16(&mem, color_base as usize + 2), 0x07e0);
        assert_eq!(get_u16(&mem, z_base as usize + 2), 200);
        // Row 1 px 1: alpha blended red (31,0,0) with green (0,31,0) -> (15,15,0) -> (15<<11)|(15<<6)|0 = 0x7bc0
        assert_eq!(get_u16(&mem, (color_base + stride + 2) as usize), 0x7bc0);
        assert_eq!(get_u16(&mem, (z_base + stride + 2) as usize), 150);
        // Row 2 px 0..3: blue (0x001f)
        for x in 0..3u32 {
            assert_eq!(get_u16(&mem, (color_base + 2 * stride + x * 2) as usize), 0x001f);
        }

        // 2) Clipped blit: reset buffer, clip top=1, bottom=0, left=1, right=4 (so only x=1..2 on rows 1..3)
        for y in 0..4u32 {
            for x in 0..8u32 {
                put_u16(&mut mem, (color_base + y * stride + x * 2) as usize, 0x07e0);
                put_u16(&mut mem, (z_base + y * stride + x * 2) as usize, 200);
            }
        }
        let ok2 = unsafe {
            iso_sprite_z_blit_whole_inner(
                mem.as_mut_ptr(),
                mem.len(),
                color_base,
                stride,
                z_base,
                stride,
                spr,
                pal,
                50,
                z_lut,
                Some((1, 1, 4, 0)),
            )
        };
        assert!(ok2);
        // Row 0 skipped by top clip
        assert_eq!(get_u16(&mem, color_base as usize), 0x07e0);
        // Row 1 px 1 visible -> blended 0x7bc0
        assert_eq!(get_u16(&mem, (color_base + stride + 2) as usize), 0x7bc0);
        // Row 2: px 0 clipped by left=1, px 1 visible -> blue, px 2 clipped by right=4 (width-4=2)
        assert_eq!(get_u16(&mem, (color_base + 2 * stride) as usize), 0x07e0);
        assert_eq!(get_u16(&mem, (color_base + 2 * stride + 2) as usize), 0x001f);
        assert_eq!(get_u16(&mem, (color_base + 2 * stride + 4) as usize), 0x07e0);

        // 3) Tightly-bounded bottom-right edge: visible row ends at exact end of guest memory
        //    (old `vis_h * stride` check would overshoot past `mem.len()` and falsely fallback).
        let tight_stride = 1600u32; // 800 px
        let tight_c_row2 = (mem.len() as u32) - 4; // only 2 visible pixels fit before mem.len()
        let tight_c_base = tight_c_row2 - 2 * tight_stride - 2; // clip_left=1, clip_top=2
        let tight_z_row2 = tight_c_row2 - 0x40;
        let tight_z_base = tight_z_row2 - 2 * tight_stride - 2;
        put_u16(&mut mem, tight_c_row2 as usize, 0x07e0);
        put_u16(&mut mem, tight_c_row2 as usize + 2, 0x07e0);
        put_u16(&mut mem, tight_z_row2 as usize, 200);
        put_u16(&mut mem, tight_z_row2 as usize + 2, 200);
        let ok3 = unsafe {
            iso_sprite_z_blit_whole_inner(
                mem.as_mut_ptr(),
                mem.len(),
                tight_c_base,
                tight_stride,
                tight_z_base,
                tight_stride,
                spr,
                pal,
                50,
                z_lut,
                Some((1, 2, 3, 0)), // vis_w = 6 - 1 - 3 = 2 px, vis_h = 1 row (row 2)
            )
        };
        assert!(ok3, "tight bottom-right edge clip must not falsely fallback");
        assert_eq!(get_u16(&mem, tight_c_row2 as usize), 0x001f);
        assert_eq!(get_u16(&mem, tight_c_row2 as usize + 2), 0x001f);
    }

    #[test]
    fn pass0_draw_skip_guards_all_conditions() {
        let mut mem = vec![0u8; 0x700000];
        let ebp = 0x1000u32;
        let draw_ctx = 0x2000u32;
        put_u32(&mut mem, (ebp - 0x1c) as usize, 0x0000_0001); // saved esi (!g_scrolling)
        put_u32(&mut mem, (ebp + 0x08) as usize, draw_ctx);
        put_u32(&mut mem, (ebp + 0x0c) as usize, 0); // opt_rect == NULL
        put_u32(&mut mem, (draw_ctx + 0x58) as usize, 0x8); // Pass 0 bitmask (bit 3 only)
        put_u32(&mut mem, (draw_ctx + 0x64) as usize, 0); // flags[3] == 0
        put_u32(&mut mem, GLOBAL_COLOR_PTR as usize, 0);
        put_u32(&mut mem, GLOBAL_Z_PTR as usize, 0);

        // Happy path: Pass 0 skips and returns saved esi.
        assert_eq!(pass0_draw_skip_check(&mem, ebp), Some(1));

        // Pass 1 (flags = 0x7) must NOT skip.
        put_u32(&mut mem, (draw_ctx + 0x58) as usize, 0x7);
        assert_eq!(pass0_draw_skip_check(&mem, ebp), None);
        // Any of bit 0, 1, or 2 set must NOT skip.
        for bit in [0x1, 0x2, 0x4] {
            put_u32(&mut mem, (draw_ctx + 0x58) as usize, 0x8 | bit);
            assert_eq!(pass0_draw_skip_check(&mem, ebp), None);
        }
        put_u32(&mut mem, (draw_ctx + 0x58) as usize, 0x8);

        // Non-null opt_rect (thumbnail/pick) must NOT skip.
        put_u32(&mut mem, (ebp + 0x0c) as usize, 0x6f0bc0);
        assert_eq!(pass0_draw_skip_check(&mem, ebp), None);
        put_u32(&mut mem, (ebp + 0x0c) as usize, 0);

        // Non-zero flags[3] (custom origin) must NOT skip.
        put_u32(&mut mem, (draw_ctx + 0x64) as usize, 1);
        assert_eq!(pass0_draw_skip_check(&mem, ebp), None);
        put_u32(&mut mem, (draw_ctx + 0x64) as usize, 0);

        // Non-null locked color or Z surface pointer must NOT skip.
        put_u32(&mut mem, GLOBAL_COLOR_PTR as usize, 0x300000);
        assert_eq!(pass0_draw_skip_check(&mem, ebp), None);
        put_u32(&mut mem, GLOBAL_COLOR_PTR as usize, 0);
        put_u32(&mut mem, GLOBAL_Z_PTR as usize, 0x400000);
        assert_eq!(pass0_draw_skip_check(&mem, ebp), None);
    }

    #[test]
    fn spr2_caller_va_histogram_tracks_counts_ignores_zero_and_handles_overflow() {
        let slots_va: [AtomicU32; SPR2_CALLER_SLOTS] =
            [const { AtomicU32::new(0) }; SPR2_CALLER_SLOTS];
        let slots_cnt: [AtomicU64; SPR2_CALLER_SLOTS] =
            [const { AtomicU64::new(0) }; SPR2_CALLER_SLOTS];
        let overflow = AtomicU64::new(0);

        // Zero return address must be ignored without consuming a slot or overflow.
        record_spr2_caller_va_in(&slots_va, &slots_cnt, &overflow, 0);
        assert_eq!(slots_va[0].load(Ordering::Relaxed), 0);
        assert_eq!(slots_cnt[0].load(Ordering::Relaxed), 0);
        assert_eq!(overflow.load(Ordering::Relaxed), 0);

        // Repeated calls from the same caller VA coalesce into one slot.
        for _ in 0..5 {
            record_spr2_caller_va_in(&slots_va, &slots_cnt, &overflow, 0x004c_a790);
        }
        for _ in 0..3 {
            record_spr2_caller_va_in(&slots_va, &slots_cnt, &overflow, 0x004c_a8f1);
        }
        assert_eq!(slots_va[0].load(Ordering::Relaxed), 0x004c_a790);
        assert_eq!(slots_cnt[0].load(Ordering::Relaxed), 5);
        assert_eq!(slots_va[1].load(Ordering::Relaxed), 0x004c_a8f1);
        assert_eq!(slots_cnt[1].load(Ordering::Relaxed), 3);
        assert_eq!(slots_va[2].load(Ordering::Relaxed), 0);

        // Fill the remaining 30 slots (total 32 distinct VAs).
        for idx in 2..SPR2_CALLER_SLOTS {
            let va = 0x0049_0000 + (idx as u32) * 0x10;
            record_spr2_caller_va_in(&slots_va, &slots_cnt, &overflow, va);
            record_spr2_caller_va_in(&slots_va, &slots_cnt, &overflow, va);
        }
        assert_eq!(overflow.load(Ordering::Relaxed), 0);
        for idx in 2..SPR2_CALLER_SLOTS {
            assert_eq!(
                slots_va[idx].load(Ordering::Relaxed),
                0x0049_0000 + (idx as u32) * 0x10
            );
            assert_eq!(slots_cnt[idx].load(Ordering::Relaxed), 2);
        }

        // Distinct VAs beyond 32 spill into `overflow`, while existing VAs still hit their slot.
        record_spr2_caller_va_in(&slots_va, &slots_cnt, &overflow, 0x004f_0001);
        record_spr2_caller_va_in(&slots_va, &slots_cnt, &overflow, 0x004f_0002);
        record_spr2_caller_va_in(&slots_va, &slots_cnt, &overflow, 0x004c_a790);
        assert_eq!(overflow.load(Ordering::Relaxed), 2);
        assert_eq!(slots_cnt[0].load(Ordering::Relaxed), 6);
    }

    #[test]
    fn e2_2_neon_spans_match_scalar_over_skip_mixed_and_tail_blocks() {
        // Exercises >= 48 pixels (16-px all-0xff NEON skip + 16-px mixed + 16-px skip + 5-px tail).
        const COUNT: usize = 53;
        let mut mem = vec![0u8; 0x700000];
        let lut_addr = 0x668440usize;
        for m in 0..255usize {
            mem[lut_addr + m] = (m & 7) as u8;
        }
        mem[lut_addr + 255] = 0xff;

        // Test iso_z_mask_span_unchecked
        let mask_base = 0x10000u32;
        let dst_z = 0x11000u32;
        let src_z = 0x12000u32;
        let dst_c = 0x13000u32;
        let src_c = 0x14000u32;
        for i in 0..COUNT {
            mem[mask_base as usize + i] = 0xff;
            let dz: u16 = 200;
            let sz: u16 = if i % 2 == 0 { 100 } else { 300 };
            let dc: u16 = 0x1111;
            let sc: u16 = (0x2000 + i) as u16;
            mem[dst_z as usize + i * 2..dst_z as usize + i * 2 + 2].copy_from_slice(&dz.to_le_bytes());
            mem[src_z as usize + i * 2..src_z as usize + i * 2 + 2].copy_from_slice(&sz.to_le_bytes());
            mem[dst_c as usize + i * 2..dst_c as usize + i * 2 + 2].copy_from_slice(&dc.to_le_bytes());
            mem[src_c as usize + i * 2..src_c as usize + i * 2 + 2].copy_from_slice(&sc.to_le_bytes());
        }
        // Block 0 (0..16): all 0xff (NEON skip)
        // Block 1 (16..32): mixed active pixels (both z_pass and z_reject)
        // Block 2 (32..48): all 0xff (NEON skip)
        // Tail (48..53): active pixels
        for &idx in &[16usize, 19, 24, 31, 48, 50, 52] {
            mem[mask_base as usize + idx] = 0x00;
        }
        unsafe {
            iso_z_mask_span_unchecked(
                mem.as_mut_ptr(),
                mask_base,
                dst_z,
                src_z,
                dst_c,
                src_c,
                COUNT as u32,
                10,
            );
        }
        for i in 0..COUNT {
            assert_eq!(mem[mask_base as usize + i], 0xff, "mask[{i}] not cleared to 0xff");
            let dz = u16::from_le_bytes(mem[dst_z as usize + i * 2..dst_z as usize + i * 2 + 2].try_into().unwrap());
            let dc = u16::from_le_bytes(mem[dst_c as usize + i * 2..dst_c as usize + i * 2 + 2].try_into().unwrap());
            let active = [16usize, 19, 24, 31, 48, 50, 52].contains(&i);
            if active && i % 2 == 0 {
                assert_eq!(dz, 110, "z_pass dst_z[{i}]");
                assert_eq!(dc, (0x2000 + i) as u16, "z_pass dst_c[{i}]");
            } else {
                assert_eq!(dz, 200, "unchanged dst_z[{i}]");
                assert_eq!(dc, 0x1111, "unchanged dst_c[{i}]");
            }
        }

        // Test iso_masked_span_unchecked
        let m_row = 0x20000u32;
        let s_row = 0x21000u32;
        let pal = 0x22000u32;
        let dz_row = 0x23000u32;
        let dc_row = 0x24000u32;
        let z_tbl = 0x25000u32;
        for i in 0..256u16 {
            let p: u16 = i.wrapping_mul(0x0103) ^ 0x5a5a;
            mem[pal as usize + (i as usize) * 2..pal as usize + (i as usize) * 2 + 2]
                .copy_from_slice(&p.to_le_bytes());
        }
        let z_ptrs = [
            z_tbl,
            z_tbl + 0x200,
            z_tbl + 0x400,
            z_tbl + 0x600,
            z_tbl + 0x800,
            z_tbl + 0xa00,
            z_tbl + 0xc00,
            z_tbl + 0xe00,
        ];
        let z_offs = [50, 40, 0, 0, 25, 50, 25, 50];
        let start_x = 3u32;
        for x in 0..(start_x as usize + COUNT) {
            mem[m_row as usize + x] = 0xff;
            mem[s_row as usize + x] = (x & 0xff) as u8;
            mem[dz_row as usize + x * 2..dz_row as usize + x * 2 + 2]
                .copy_from_slice(&150u16.to_le_bytes());
            mem[dc_row as usize + x * 2..dc_row as usize + x * 2 + 2]
                .copy_from_slice(&0x3333u16.to_le_bytes());
            for (k, &zp) in z_ptrs.iter().enumerate() {
                let zv = ((k * 10 + (x & 7) * 5) as u16).to_le_bytes();
                mem[zp as usize + x * 2..zp as usize + x * 2 + 2].copy_from_slice(&zv);
            }
        }
        for &(rel, mval) in &[
            (16usize, 0u8),
            (17, 1),
            (18, 2),
            (19, 3),
            (20, 4),
            (21, 5),
            (22, 6),
            (23, 7),
            (49, 2),
            (52, 5),
        ] {
            mem[m_row as usize + start_x as usize + rel] = mval;
        }
        unsafe {
            iso_masked_span_unchecked(
                mem.as_mut_ptr(),
                m_row,
                s_row,
                pal,
                dz_row,
                dc_row,
                start_x,
                COUNT as u32,
                60,
                &z_ptrs,
                &z_offs,
            );
        }
        for rel in 0..COUNT {
            let x = start_x as usize + rel;
            assert_eq!(mem[m_row as usize + x], 0xff, "masked m[{rel}] not cleared");
            let dz = u16::from_le_bytes(mem[dz_row as usize + x * 2..dz_row as usize + x * 2 + 2].try_into().unwrap());
            let dc = u16::from_le_bytes(mem[dc_row as usize + x * 2..dc_row as usize + x * 2 + 2].try_into().unwrap());
            let expected_m = match rel {
                16 => Some(0usize),
                17 => Some(1),
                18 => Some(2),
                19 => Some(3),
                20 => Some(4),
                21 => Some(5),
                22 => Some(6),
                23 => Some(7),
                49 => Some(2),
                52 => Some(5),
                _ => None,
            };
            if let Some(k) = expected_m {
                let zv = (k * 10 + (x & 7) * 5) as i32 + z_offs[k] + 60;
                if zv <= 151 {
                    let expected_c = ((x as u16) & 0xff).wrapping_mul(0x0103) ^ 0x5a5a;
                    assert_eq!(dz, zv as u16, "masked dz[{rel}] k={k}");
                    assert_eq!(dc, expected_c, "masked dc[{rel}] k={k}");
                } else {
                    assert_eq!(dz, 150, "masked reject dz[{rel}] k={k}");
                    assert_eq!(dc, 0x3333, "masked reject dc[{rel}] k={k}");
                }
            } else {
                assert_eq!(dz, 150, "masked untouched dz[{rel}]");
                assert_eq!(dc, 0x3333, "masked untouched dc[{rel}]");
            }
        }
    }

    #[test]
    fn alpha_blend_lut_init_rejects_overflow_constants_with_zero_mutation() {
        let mut mem = vec![0u8; 0x6f0000];
        put_f32(&mut mem, 0x666578, 0.5);
        put_f32(&mut mem, 0x6682d4, 1.0 / 512.0);
        put_f32(&mut mem, 0x6682d8, 1.0e30);
        mem[0x6ede64] = 0;
        mem[0x6e5e5c..0x6e5e5c + 32768].fill(0xab);

        let ok = unsafe { alpha_blend_lut_init_inner(mem.as_mut_ptr(), mem.len()) };
        assert!(!ok, "huge finite constant must fall back rather than saturate i64");
        assert_eq!(mem[0x6ede64], 0, "fallback must not mutate init flag");
        assert!(
            mem[0x6e5e5c..0x6e5e5c + 32768].iter().all(|&b| b == 0xab),
            "fallback must not mutate LUT"
        );
    }

    #[test]
    fn iso_floor_tile_whole_interleaved_heap_and_aliasing_bits() {
        struct MockHost {
            regs: [u32; 16],
            mem: Vec<u8>,
        }
        impl KernelHost for MockHost {
            fn k_get_reg(&mut self, idx: usize) -> u32 {
                self.regs[idx]
            }
            fn k_set_reg(&mut self, idx: usize, val: u32) {
                self.regs[idx] = val;
            }
            fn k_mem(&mut self) -> &[u8] {
                &self.mem
            }
            fn k_mem_mut(&mut self) -> &mut [u8] {
                &mut self.mem
            }
        }

        // Interleaved heap layout:
        // - Floor texture rows split across 0x10000 and 0x50000 (straddling `this`, FB, and wall_entries!)
        // - Wall texture row pointer array at 0x14000, wall texture pixel rows at 0x60000 (far across FB!)
        // - Column 0 wall entries at 0x18000, Column 7 wall entries at 0x48000 (straddling FB at 0x20000!)
        // - `this` at 0x20000? Wait: put `this` at 0x1c000, color FB at 0x24000, z FB at 0x34000.
        let mut h = MockHost {
            regs: [0u32; 16],
            mem: vec![0u8; 0x700000],
        };
        let this_va = 0x1c000u32;
        let heights_va = 0x1b000u32;
        let tex_rows_0 = 0x14000u32;
        let color_fb = 0x24000u32;
        let z_fb = 0x34000u32;
        let esp = 0x8000u32;

        let setup_interleaved = |mem: &mut [u8]| {
            mem.fill(0);
            let pitch = 320u32;
            put_u32(mem, 0x6f0bbc, pitch);
            put_u16(mem, 0x6f0bc0, 0);
            put_u16(mem, 0x6f0bc2, 0);
            put_u16(mem, 0x6f0bc4, 160);
            put_u16(mem, 0x6f0bc6, 160);
            put_u32(mem, 0x6f0bcc, color_fb);
            put_u32(mem, 0x6f0bd0, z_fb);
            put_u32(mem, 0x6f0bd4, pitch);

            mem[heights_va as usize..heights_va as usize + 4].copy_from_slice(&[2, 4, 3, 1]);
            mem[(this_va + 0x0c) as usize..(this_va + 0x10) as usize]
                .copy_from_slice(&[1, 14, 11, 4]);
            mem[(this_va + 0x360) as usize..(this_va + 0x364) as usize]
                .copy_from_slice(&[1, 7, 15, 9]);
            put_u32(mem, (this_va + 0x18) as usize, 0x0456_0123);
            put_u32(mem, (this_va + 0x1c) as usize, 0x0abc_0789);
            put_u32(mem, (this_va + 0x4c) as usize, 16);
            put_u32(mem, (this_va + 0x70) as usize, tex_rows_0);
            put_u32(mem, (this_va + 0x78) as usize, tex_rows_0);
            put_u32(mem, (this_va + 0x7c) as usize, 16);
            put_u32(mem, (this_va + 0x370) as usize, 10);
            put_u32(mem, (this_va + 0x374) as usize, 5);
            mem[(this_va + 0x378) as usize] = 0;
            put_u32(mem, (this_va + 0x37c) as usize, 0);

            // Split floor/wall texture rows on opposite sides of FB and `this`!
            for r in 0..20usize {
                let row_addr = if r < 8 {
                    0x10000u32 + (r as u32) * 512
                } else {
                    0x50000u32 + ((r - 8) as u32) * 512
                };
                put_u32(mem, tex_rows_0 as usize + r * 4, row_addr);
                for b in 0..512usize {
                    mem[row_addr as usize + b] = ((r * 13 + b * 5 + 1) & 0xff) as u8;
                }
            }
            // Wall texture pixels in a far-away heap block at 0x60000 (row[0..16] pointed to 0x60000+ for wall? Wait:
            // reuse tex_rows_0: even rows at 0x10000 and 0x50000 already straddle color_fb/z_fb/this!)
            // Also split column wall_entries across 0x18000 (cols 0..4) and 0x48000 (cols 4..8).
            for col_idx in 0..32u32 {
                let lp = this_va + 0xe0 + col_idx * 20;
                let base_e = if col_idx < 4 {
                    0x18000 + col_idx * 120
                } else {
                    0x48000 + col_idx * 120
                };
                put_u32(mem, lp as usize, base_e);
                put_u32(mem, (lp + 4) as usize, base_e + 120);
                for ei in 0..3u32 {
                    let ep = (base_e + ei * 40) as usize;
                    put_u32(mem, ep + 0x04, [2, 7, 12][ei as usize]);
                    put_u32(mem, ep + 0x08, 3);
                    put_u32(mem, ep + 0x0c, 0);
                    put_u32(mem, ep + 0x10, 0.5f32.to_bits());
                    put_u32(mem, ep + 0x14, 0);
                }
            }

            put_u32(mem, esp as usize, 0xdead_beef);
            put_u32(mem, (esp + 4) as usize, 40);
            put_u32(mem, (esp + 8) as usize, 80);
            put_u32(mem, (esp + 12) as usize, heights_va);
            put_u32(mem, (esp + 16) as usize, 1);
        };

        setup_interleaved(&mut h.mem);
        h.regs[ECX] = this_va;
        h.regs[ESP] = esp;
        let ok_before = FLOOR_CLIP_OK.load(Ordering::Relaxed);
        let fb_before = FLOOR_CLIP_FB.load(Ordering::Relaxed);
        assert_eq!(
            iso_floor_tile_whole(&mut h, true),
            1,
            "interleaved heap rows & split column vectors must NOT falsely trigger aliasing fallback"
        );
        assert_eq!(FLOOR_CLIP_OK.load(Ordering::Relaxed), ok_before + 1);
        assert_eq!(FLOOR_CLIP_FB.load(Ordering::Relaxed), fb_before);

        // Verify `this` read-only head `[this, this + 0xe0)` is allowed to sit near/straddle
        // texture rows when `[this + 0xe0, this + 0x360)` stays disjoint.
        setup_interleaved(&mut h.mem);
        h.mem[(this_va + 0x0c) as usize..(this_va + 0x10) as usize].copy_from_slice(&[1, 4, 3, 2]);
        put_u32(&mut h.mem, tex_rows_0 as usize + 4, this_va + 0x20);
        h.regs[ECX] = this_va;
        h.regs[ESP] = esp;
        assert_eq!(
            iso_floor_tile_whole(&mut h, true),
            1,
            "read-only [this+0x20..+0x70) must not false-conflict with this_write [this+0xe0..+0x360)"
        );

        // Verify true aliasing bits fb(14..=17) individually:
        // fb(14): dc_range overlaps dz_range
        setup_interleaved(&mut h.mem);
        put_u32(&mut h.mem, 0x6f0bd0, color_fb);
        FLOOR_CLIP_FB_MASK.store(0, Ordering::Relaxed);
        h.regs[ECX] = this_va;
        h.regs[ESP] = esp;
        assert_eq!(iso_floor_tile_whole(&mut h, true), 0);
        assert_ne!(FLOOR_CLIP_FB_MASK.load(Ordering::Relaxed) & (1 << 14), 0, "expected fb(14)");

        // fb(15): floor_tex_data overlaps this_write [this+0xe0..+0x360)
        setup_interleaved(&mut h.mem);
        put_u32(&mut h.mem, tex_rows_0 as usize + 4 * 4, this_va + 0xe0);
        FLOOR_CLIP_FB_MASK.store(0, Ordering::Relaxed);
        h.regs[ECX] = this_va;
        h.regs[ESP] = esp;
        assert_eq!(iso_floor_tile_whole(&mut h, true), 0);
        assert_ne!(FLOOR_CLIP_FB_MASK.load(Ordering::Relaxed) & (1 << 15), 0, "expected fb(15)");

        // fb(16): wall_tex_rows_range and wall_tex_px overlap drawn dc_range
        setup_interleaved(&mut h.mem);
        let fb_hit = color_fb + 72 * 320 + 80;
        h.mem[(this_va + 0x360) as usize..(this_va + 0x364) as usize].copy_from_slice(&[0, 0, 0, 0]);
        // Floor uses alt=true (`tex_rows_1` = `tex_rows_0`), while wall uses `tex_rows_0` (`fb_hit`).
        put_u32(&mut h.mem, (this_va + 0x37c) as usize, 1);
        put_u32(&mut h.mem, (this_va + 0x78) as usize, tex_rows_0);
        put_u32(&mut h.mem, (this_va + 0x70) as usize, fb_hit);
        put_u32(&mut h.mem, fb_hit as usize, 0x50000);
        FLOOR_CLIP_FB_MASK.store(0, Ordering::Relaxed);
        h.regs[ECX] = this_va;
        h.regs[ESP] = esp;
        assert_eq!(iso_floor_tile_whole(&mut h, true), 0);
        assert_ne!(FLOOR_CLIP_FB_MASK.load(Ordering::Relaxed) & (1 << 16), 0, "expected fb(16) on wall_tex_rows");

        // Also verify `wall_tex_px` (when `wall_tex_rows_range` is disjoint!) triggers fb(16).
        setup_interleaved(&mut h.mem);
        let wall_rows_alt = 0x15000u32;
        h.mem[(this_va + 0x360) as usize..(this_va + 0x364) as usize].copy_from_slice(&[0, 0, 0, 0]);
        put_u32(&mut h.mem, (this_va + 0x37c) as usize, 1);
        put_u32(&mut h.mem, (this_va + 0x78) as usize, tex_rows_0);
        put_u32(&mut h.mem, (this_va + 0x70) as usize, wall_rows_alt);
        put_u32(&mut h.mem, wall_rows_alt as usize, fb_hit);
        FLOOR_CLIP_FB_MASK.store(0, Ordering::Relaxed);
        h.regs[ECX] = this_va;
        h.regs[ESP] = esp;
        assert_eq!(iso_floor_tile_whole(&mut h, true), 0);
        assert_ne!(FLOOR_CLIP_FB_MASK.load(Ordering::Relaxed) & (1 << 16), 0, "expected fb(16) on wall_tex_px");

        // fb(17): active wall entry overlaps `this`
        setup_interleaved(&mut h.mem);
        let bad_lp = this_va + 0xe0;
        let bad_entries = this_va + 0x360;
        put_u32(&mut h.mem, bad_lp as usize, bad_entries);
        put_u32(&mut h.mem, (bad_lp + 4) as usize, bad_entries + 120);
        for ei in 0..3u32 {
            let ep = (bad_entries + ei * 40) as usize;
            put_u32(&mut h.mem, ep + 0x04, [2, 7, 12][ei as usize]);
            put_u32(&mut h.mem, ep + 0x08, 3);
            put_u32(&mut h.mem, ep + 0x0c, 0);
            put_u32(&mut h.mem, ep + 0x10, 0.5f32.to_bits());
            put_u32(&mut h.mem, ep + 0x14, 0);
        }
        FLOOR_CLIP_FB_MASK.store(0, Ordering::Relaxed);
        h.regs[ECX] = this_va;
        h.regs[ESP] = esp;
        assert_eq!(iso_floor_tile_whole(&mut h, true), 0);
        assert_ne!(FLOOR_CLIP_FB_MASK.load(Ordering::Relaxed) & (1 << 17), 0, "expected fb(17)");
    }

    #[test]
    fn test_op41_op42_interleaved_heap_and_true_aliasing() {
        struct MockHost {
            regs: [u32; 16],
            mem: Vec<u8>,
        }
        impl KernelHost for MockHost {
            fn k_get_reg(&mut self, idx: usize) -> u32 {
                self.regs[idx]
            }
            fn k_set_reg(&mut self, idx: usize, val: u32) {
                self.regs[idx] = val;
            }
            fn k_mem(&mut self) -> &[u8] {
                &self.mem
            }
            fn k_mem_mut(&mut self) -> &mut [u8] {
                &mut self.mem
            }
        }
        let put_u16 = |m: &mut [u8], addr: usize, v: u16| {
            m[addr..addr + 2].copy_from_slice(&v.to_le_bytes());
        };
        let put_u32 = |m: &mut [u8], addr: usize, v: u32| {
            m[addr..addr + 4].copy_from_slice(&v.to_le_bytes());
        };

        // Shared 0x700000-byte guest RAM covering static scratch buffers:
        // MASK_BUF=0x6c6664, COLOR_BUF=0x6ede70, MASK_LUT=0x668440, ZERO_Z_ROW=0x668540.
        let mut h = MockHost {
            regs: [0; 16],
            mem: vec![0u8; 0x700000],
        };

        // Interleaved heap layout:
        //   mask_stream  @ 0x10000  (LOW)
        //   mask_spr     @ 0x20000  (MIDDLE - between mask_stream & color_stream!)
        //   color_spr    @ 0x20040  (MIDDLE)
        //   dst_color    @ 0x24000  (MIDDLE - straddled by merged src_range!)
        //   dst_z        @ 0x28000  (MIDDLE - straddled by merged src_range!)
        //   color_stream @ 0x40000  (HIGH)
        let esp = 0x08000u32;
        let mask_stream = 0x10000u32;
        let color_stream = 0x40000u32;
        let mask_spr = 0x20000u32;
        let color_spr = 0x20040u32;
        let dst_c = 0x24000u32;
        let dst_z = 0x28000u32;
        let src_z_row = 0x30000u32;
        let pal = 0x32000u32;
        let clip_rect = 0x33000u32;
        let draw_ctx = 0x34000u32;
        let z_table_obj = 0x35000u32;
        let row_tbl = 0x36000u32;

        // SPR2 stream encoding for 2 rows of 4 pixels:
        // Row header: cmd=4, len=8; cmd=3, count=4, 4 bytes payload; then second row; cmd=5, 0 (EOF).
        let write_spr2_stream = |m: &mut [u8], base: u32, payload: [u8; 4]| {
            let mut p = base as usize;
            for _ in 0..2 {
                m[p] = 4;
                m[p + 1] = 8;
                m[p + 2] = 3;
                m[p + 3] = 4;
                m[p + 4..p + 8].copy_from_slice(&payload);
                p += 8;
            }
            m[p] = 5;
            m[p + 1] = 0;
        };

        // --- Test op=41 (IsoZMaskDrawWhole) ---
        let setup_op41 = |m: &mut [u8], c_stream_addr: u32| {
            m[0x08000..0x48000].fill(0);
            write_spr2_stream(m, mask_stream, [0x01, 0x01, 0xff, 0x01]);
            write_spr2_stream(m, c_stream_addr, [1, 2, 3, 4]);
            // Palette: entry i -> 0x1000 + i
            for i in 0..256u16 {
                put_u16(m, pal as usize + (i as usize) * 2, 0x1000 + i);
            }
            // Spr2State: vt (+0x00), src (+0x08), rem (+0x0c), pal_base (+0x10), eof (+0x14)
            put_u32(m, mask_spr as usize, SPR2_VTABLE_VA);
            put_u32(m, mask_spr as usize + 0x08, mask_stream);
            put_u32(m, color_spr as usize, SPR2_VTABLE_VA);
            put_u32(m, color_spr as usize + 0x08, c_stream_addr);
            put_u32(m, color_spr as usize + 0x10, pal);
            // dst_z initialized to 0x7fff (far) so all masked pixels pass Z-test
            for r in 0..2usize {
                for x in 0..4usize {
                    put_u16(m, dst_z as usize + (r * 8 + x) * 2, 0x7fff);
                    put_u16(m, dst_c as usize + (r * 8 + x) * 2, 0x0000);
                }
            }
            for x in 0..4usize {
                put_u16(m, src_z_row as usize + x * 2, 100);
            }
            // clip_rect = (0, 0, 0, 0)
            put_u32(m, clip_rect as usize, 0);
            put_u32(m, clip_rect as usize + 4, 0);
            put_u32(m, clip_rect as usize + 8, 0);
            put_u32(m, clip_rect as usize + 12, 0);
            // draw_ctx: zoom=1 (+0x20), ctx_y_off=0 (+0x24), ctx_z_add=10 (+0x28), z_table_obj (+0x44)
            put_u32(m, draw_ctx as usize + 0x20, 1);
            put_u32(m, draw_ctx as usize + 0x24, 0);
            put_u32(m, draw_ctx as usize + 0x28, 10);
            put_u32(m, draw_ctx as usize + 0x44, z_table_obj);
            put_u32(m, z_table_obj as usize + ((3 - 1) * 4 + 4) as usize, row_tbl);
            for i in 0..32usize {
                put_u16(m, row_tbl as usize + i * 2, 20);
            }
            // Stack args for op=41:
            put_u32(m, esp as usize, 0xdeadbeef);
            put_u32(m, esp as usize + 0x08, 0); // y_init
            put_u32(m, esp as usize + 0x0c, 4); // width
            put_u32(m, esp as usize + 0x10, 2); // height
            put_u32(m, esp as usize + 0x14, color_spr);
            put_u32(m, esp as usize + 0x18, mask_spr);
            put_u32(m, esp as usize + 0x1c, dst_c);
            put_u32(m, esp as usize + 0x20, 8); // dst_color_stride_px
            put_u32(m, esp as usize + 0x24, dst_z);
            put_u32(m, esp as usize + 0x28, 8); // dst_z_stride_px
            put_u32(m, esp as usize + 0x2c, clip_rect);
            put_u32(m, esp as usize + 0x30, src_z_row);
            put_u32(m, esp as usize + 0x34, draw_ctx);
            put_u32(m, esp as usize + 0x38, 5); // z_offset
        };

        // 1) Interleaved non-aliasing must SUCCEED with 0 fallbacks!
        setup_op41(&mut h.mem, color_stream);
        ZMASK_WHOLE_FB_MASK.store(0, Ordering::Relaxed);
        h.regs[ESP] = esp;
        assert_eq!(iso_z_mask_draw_whole(&mut h), 1, "op=41 interleaved heap must not fall back");
        assert_eq!(ZMASK_WHOLE_FB_MASK.load(Ordering::Relaxed), 0);
        // Pixel 0 (mask=1): drawn with pal[1]=0x1001, z=100+20+10+5=135
        assert_eq!(u16::from_le_bytes([h.mem[dst_c as usize], h.mem[dst_c as usize + 1]]), 0x1001);
        assert_eq!(u16::from_le_bytes([h.mem[dst_z as usize], h.mem[dst_z as usize + 1]]), 135);
        // Pixel 2 (mask=0): untouched
        assert_eq!(u16::from_le_bytes([h.mem[dst_c as usize + 4], h.mem[dst_c as usize + 5]]), 0x0000);

        // 2) True aliasing (color_stream overlaps dst_c) MUST fall back to fb(17) with 0 writes!
        setup_op41(&mut h.mem, dst_c);
        ZMASK_WHOLE_FB_MASK.store(0, Ordering::Relaxed);
        h.regs[ESP] = esp;
        assert_eq!(iso_z_mask_draw_whole(&mut h), 0, "op=41 true aliasing must fall back");
        assert_ne!(ZMASK_WHOLE_FB_MASK.load(Ordering::Relaxed) & (1 << 17), 0, "expected op=41 fb(17)");
        // dst_z must remain untouched (0x7fff)
        assert_eq!(u16::from_le_bytes([h.mem[dst_z as usize], h.mem[dst_z as usize + 1]]), 0x7fff);

        // --- Test op=42 (IsoMaskedDrawWhole) ---
        let setup_op42 = |m: &mut [u8], c_stream_addr: u32| {
            m[0x08000..0x48000].fill(0);
            // MASK_LUT @ 0x668440: map mask byte 1 -> slot 2 (uses src_z_row)
            m[0x668440..0x668540].fill(0);
            m[0x668440 + 1] = 2;
            write_spr2_stream(m, mask_stream, [0x01, 0x01, 0xff, 0x01]);
            write_spr2_stream(m, c_stream_addr, [5, 6, 7, 8]);
            for i in 0..256u16 {
                put_u16(m, pal as usize + (i as usize) * 2, 0x2000 + i);
            }
            put_u32(m, mask_spr as usize, SPR2_VTABLE_VA);
            put_u32(m, mask_spr as usize + 0x08, mask_stream);
            put_u32(m, color_spr as usize, SPR2_VTABLE_VA);
            put_u32(m, color_spr as usize + 0x08, c_stream_addr);
            for r in 0..2usize {
                for x in 0..4usize {
                    put_u16(m, dst_z as usize + (r * 8 + x) * 2, 0x7fff);
                    put_u16(m, dst_c as usize + (r * 8 + x) * 2, 0x0000);
                }
            }
            for x in 0..4usize {
                put_u16(m, src_z_row as usize + x * 2, 200);
            }
            put_u32(m, clip_rect as usize, 0);
            put_u32(m, clip_rect as usize + 4, 0);
            put_u32(m, clip_rect as usize + 8, 0);
            put_u32(m, clip_rect as usize + 12, 0);
            put_u32(m, draw_ctx as usize + 0x20, 1);
            put_u32(m, draw_ctx as usize + 0x24, 0);
            put_u32(m, draw_ctx as usize + 0x28, 10);
            put_u32(m, draw_ctx as usize + 0x44, z_table_obj);
            put_u32(m, z_table_obj as usize + ((3 - 1) * 4 + 4) as usize, row_tbl);
            put_u32(m, z_table_obj as usize + ((0x12 - 1) * 4) as usize, 16);
            for i in 0..32usize {
                put_u16(m, row_tbl as usize + i * 2, 30);
            }
            // Stack args for op=42:
            put_u32(m, esp as usize, 0xdeadbeef);
            put_u32(m, esp as usize + 0x08, 0); // y_init
            put_u32(m, esp as usize + 0x0c, 4); // width
            put_u32(m, esp as usize + 0x10, 2); // height
            put_u32(m, esp as usize + 0x14, color_spr);
            put_u32(m, esp as usize + 0x18, pal);
            put_u32(m, esp as usize + 0x1c, mask_spr);
            put_u32(m, esp as usize + 0x20, dst_c);
            put_u32(m, esp as usize + 0x24, 8); // dst_color_stride_px
            put_u32(m, esp as usize + 0x28, dst_z);
            put_u32(m, esp as usize + 0x2c, 8); // dst_z_stride_px
            put_u32(m, esp as usize + 0x30, clip_rect);
            put_u32(m, esp as usize + 0x34, src_z_row);
            put_u32(m, esp as usize + 0x38, draw_ctx);
        };

        // 3) Interleaved non-aliasing must SUCCEED with 0 fallbacks!
        setup_op42(&mut h.mem, color_stream);
        MASKED_WHOLE_FB_MASK.store(0, Ordering::Relaxed);
        h.regs[ESP] = esp;
        assert_eq!(iso_masked_draw_whole(&mut h), 1, "op=42 interleaved heap must not fall back");
        assert_eq!(MASKED_WHOLE_FB_MASK.load(Ordering::Relaxed), 0);
        assert_eq!(u16::from_le_bytes([h.mem[dst_c as usize], h.mem[dst_c as usize + 1]]), 0x2005);
        assert_eq!(u16::from_le_bytes([h.mem[dst_z as usize], h.mem[dst_z as usize + 1]]), 240);
        // Pixel 2 (mask=0xff): untouched
        assert_eq!(u16::from_le_bytes([h.mem[dst_c as usize + 4], h.mem[dst_c as usize + 5]]), 0x0000);

        // 4) True aliasing (color_stream overlaps dst_z) MUST fall back to fb(19) with 0 writes!
        setup_op42(&mut h.mem, dst_z);
        MASKED_WHOLE_FB_MASK.store(0, Ordering::Relaxed);
        h.regs[ESP] = esp;
        assert_eq!(iso_masked_draw_whole(&mut h), 0, "op=42 true aliasing must fall back");
        assert_ne!(MASKED_WHOLE_FB_MASK.load(Ordering::Relaxed) & (1 << 19), 0, "expected op=42 fb(19)");
        assert_eq!(u16::from_le_bytes([h.mem[dst_c as usize], h.mem[dst_c as usize + 1]]), 0x0000);
    }

    #[test]
    fn world_capture_ignores_stale_win_rects_during_scrolling() {
        use crate::smooth_pan::{FrameCameraMeta, PanMode, SmoothPanState, HUD_TOP_LIVE};

        struct MockHost {
            regs: [u32; 16],
            mem: Vec<u8>,
            smooth_pan: Arc<SmoothPanState>,
        }
        impl KernelHost for MockHost {
            fn k_get_reg(&mut self, idx: usize) -> u32 {
                self.regs[idx]
            }
            fn k_set_reg(&mut self, idx: usize, val: u32) {
                self.regs[idx] = val;
            }
            fn k_mem(&mut self) -> &[u8] {
                &self.mem
            }
            fn k_mem_mut(&mut self) -> &mut [u8] {
                &mut self.mem
            }
            fn k_smooth_pan(&self) -> Option<Arc<SmoothPanState>> {
                Some(Arc::clone(&self.smooth_pan))
            }
        }

        let put_u16 = |m: &mut [u8], addr: u32, v: u16| {
            m[addr as usize..addr as usize + 2].copy_from_slice(&v.to_le_bytes());
        };
        let put_u32 = |m: &mut [u8], addr: u32, v: u32| {
            m[addr as usize..addr as usize + 4].copy_from_slice(&v.to_le_bytes());
        };
        let put_rect = |m: &mut [u8], addr: u32, l: i32, t: i32, r: i32, b: i32| {
            put_u32(m, addr, l as u32);
            put_u32(m, addr + 4, t as u32);
            put_u32(m, addr + 8, r as u32);
            put_u32(m, addr + 12, b as u32);
        };

        let smooth_pan = Arc::new(SmoothPanState::new(PanMode::Smooth, 320.0, true));
        let mut h = MockHost {
            regs: [0; 16],
            mem: vec![0u8; 0x700000],
            smooth_pan: Arc::clone(&smooth_pan),
        };

        let esi: u32 = 0x100000;
        let ebp: u32 = 0x108000;
        let flags_va: u32 = 0x109000;
        let win: u32 = 0x110000;
        let scroll_rects_va: u32 = 0x120000;
        let win_1ec_rects_va: u32 = 0x121000;
        let color_va: u32 = 0x130000;
        let (w, ht) = (16u32, 12u32);
        let pitch = w * 2;

        h.regs[ESI] = esi;
        h.regs[EBP] = ebp;
        put_u32(&mut h.mem, ebp - 0x14, flags_va);
        put_u32(&mut h.mem, flags_va + 0x58, 0x7); // HasColorFlag = 1
        put_u32(&mut h.mem, esi + 0x68, win);
        put_u32(&mut h.mem, GLOBAL_COLOR_PTR, color_va);
        put_u32(&mut h.mem, GLOBAL_COLOR_PITCH, pitch);
        put_u16(&mut h.mem, GLOBAL_CLIP_RECT, 0); // top
        put_u16(&mut h.mem, GLOBAL_CLIP_RECT + 2, 0); // left
        put_u16(&mut h.mem, GLOBAL_CLIP_RECT + 4, ht as u16); // bottom
        put_u16(&mut h.mem, GLOBAL_CLIP_RECT + 6, w as u16); // right
        put_u32(&mut h.mem, GLOBAL_CAM_X, 100);
        put_u32(&mut h.mem, GLOBAL_CAM_Y, 200);
        put_u32(&mut h.mem, GLOBAL_ZOOM, 2);

        // Frame 1 (`g_scrolling = 0`): Full-screen clean green world in `win + 0x1ec`.
        h.mem[GLOBAL_SCROLLING as usize] = 0;
        put_rect(&mut h.mem, win_1ec_rects_va, 0, 0, w as i32, ht as i32);
        put_u32(&mut h.mem, win + 0x1ec, win_1ec_rects_va);
        put_u32(&mut h.mem, win + 0x1ec + 4, win_1ec_rects_va + 16);
        for px in 0..(w * ht) as usize {
            put_u16(&mut h.mem, color_va + (px * 2) as u32, 0x07E0);
        }
        world_capture(&mut h);
        assert!(smooth_pan.is_world_valid());

        // Frame 1b (`g_scrolling = 0`, idle UI tick): `win + 0x1d4` receives a child/UI dirty rect
        // (e.g. Compact HUD clock tick) where `color_va` still holds stale HUD magenta `0xF81F`,
        // while `win + 0x1ec` is empty (HouseViewer did not redraw that rect).
        // `world_capture` MUST ignore `win + 0x1d4` so stale HUD pixels never poison `world_fb`.
        let win_1d4_rects_va: u32 = 0x122000;
        put_rect(&mut h.mem, win_1d4_rects_va, 0, 6, 8, 12);
        put_u32(&mut h.mem, win + 0x1d4, win_1d4_rects_va);
        put_u32(&mut h.mem, win + 0x1d4 + 4, win_1d4_rects_va + 16);
        put_u32(&mut h.mem, win + 0x1ec, win_1ec_rects_va);
        put_u32(&mut h.mem, win + 0x1ec + 4, win_1ec_rects_va); // empty
        for y in 6..12usize {
            for x in 0..8usize {
                put_u16(&mut h.mem, color_va + ((y * w as usize + x) * 2) as u32, 0xF81F);
            }
        }
        world_capture(&mut h);
        // Restore `win + 0x1ec` to stale full-screen rect for the scrolling test below.
        put_u32(&mut h.mem, win + 0x1ec + 4, win_1ec_rects_va + 16);

        // Frame 2 Pass 0 (`g_scrolling = 1`, cam_x += 4, `flags = 0x8` -> HasColorFlag = 0):
        // Pass 0 has not drawn color yet (`color_va` still has stale red `0xF800` everywhere).
        // `world_capture` MUST ignore Pass 0 completely so `world_fb` stays at cam_x = 100.
        h.mem[GLOBAL_SCROLLING as usize] = 1;
        put_u32(&mut h.mem, GLOBAL_CAM_X, 104);
        put_rect(&mut h.mem, scroll_rects_va, 0, 0, 4, 12);
        put_u32(&mut h.mem, esi + 0x88, scroll_rects_va);
        put_u32(&mut h.mem, esi + 0x88 + 4, scroll_rects_va + 16);
        put_u32(&mut h.mem, flags_va + 0x58, 0x8); // Pass 0: HasColorFlag = 0
        for px in 0..(w * ht) as usize {
            put_u16(&mut h.mem, color_va + (px * 2) as u32, 0xF800);
        }
        world_capture(&mut h);

        // Frame 2 Pass 1 (`g_scrolling = 1`, cam_x += 4, `flags = 0x7` -> HasColorFlag = 1):
        // In `Sims.exe` (`0x4aad81`), `dx = +4` shifts world RIGHT (`0..12 -> 4..16`) and
        // draws clean blue `0x001F` into the newly-exposed LEFT L-strip `esi + 0x88` = (0, 0, 4, 12),
        // while `x = 4..16` of `color_va` holds stale red `0xF800` and `win + 0x1ec` still holds
        // the stale full-screen rect `(0, 0, 16, 12)` until `0x4a910c` clears it.
        put_u32(&mut h.mem, flags_va + 0x58, 0x7); // Pass 1: HasColorFlag = 1
        for y in 0..ht as usize {
            for x in 0..w as usize {
                let c = if x < 4 { 0x001Fu16 } else { 0xF800u16 };
                put_u16(&mut h.mem, color_va + ((y * w as usize + x) * 2) as u32, c);
            }
        }
        world_capture(&mut h);

        // Verify `world_fb` stayed 100% clean (blue x=0..4, green x=4..16; zero red HUD leak!).
        let primary = vec![0u8; (w * ht * 2) as usize];
        let mut world_out = Vec::new();
        let mut mask_out = Vec::new();
        let mut scratch = Vec::new();
        let cam = FrameCameraMeta {
            in_lot: true,
            cam_x: 104,
            cam_y: 200,
            zoom: 2,
            rotation: 0,
            hud_top_y: HUD_TOP_LIVE,
        };
        assert_eq!(
            smooth_pan.try_build_world_and_mask(
                &primary,
                pitch as usize,
                w,
                ht,
                cam,
                &mut world_out,
                &mut mask_out,
                &mut scratch,
            ),
            Some(ht)
        );
        assert_eq!(
            u16::from_le_bytes([world_out[(6 * 16 + 2) * 2], world_out[(6 * 16 + 2) * 2 + 1]]),
            0x001F,
            "newly-scrolled left L-strip esi+0x88 must be copied into world_fb!"
        );
        assert_eq!(
            u16::from_le_bytes([world_out[(6 * 16 + 10) * 2], world_out[(6 * 16 + 10) * 2 + 1]]),
            0x07E0,
            "stale win+0x1ec or Pass 0 leaked red into world_fb during g_scrolling!"
        );
    }

    static PAR_ISO_TEST_MU: Mutex<()> = Mutex::new(());

    struct ParIsoGuard {
        _lock: std::sync::MutexGuard<'static, ()>,
    }
    impl ParIsoGuard {
        fn lock() -> Self {
            let g = PAR_ISO_TEST_MU.lock().unwrap_or_else(|e| e.into_inner());
            crate::iso_parallel::set_parallel_iso_enabled(false);
            Self { _lock: g }
        }
    }
    impl Drop for ParIsoGuard {
        fn drop(&mut self) {
            crate::iso_parallel::set_parallel_iso_enabled(false);
        }
    }

    #[test]
    fn parallel_iso_pool_rapid_stress_and_park_wakeup() {
        for iter in 0..200usize {
            let bands = 1 + (iter % 4);
            let active = bands.clamp(1, crate::iso_parallel::pool_max_bands());
            let out = std::sync::Mutex::new([0u32; 4]);
            crate::iso_parallel::dispatch_bands(active, &|b| {
                let (r0, r1) = crate::iso_parallel::band_range_usize(137, active, b);
                let mut sum = 0u32;
                for r in r0..r1 {
                    sum = sum.wrapping_add((r as u32) * 3 + 1);
                }
                out.lock().unwrap()[b] = sum;
            });
            let results = *out.lock().unwrap();
            let got: u32 = results[..active].iter().copied().sum();
            let expected: u32 = (0..137u32).map(|r| r * 3 + 1).sum();
            assert_eq!(got, expected, "mismatch on iter={iter} bands={active}");
            if iter == 100 {
                // Allow workers to exhaust spin budget and park on Condvar, then wake cleanly.
                std::thread::sleep(std::time::Duration::from_millis(5));
            }
        }
    }

    #[test]
    fn parallel_iso_floor_tile_bit_exact_parity() {
        let _guard = ParIsoGuard::lock();
        struct MockHost {
            regs: [u32; 16],
            mem: Vec<u8>,
        }
        impl KernelHost for MockHost {
            fn k_get_reg(&mut self, idx: usize) -> u32 {
                self.regs[idx]
            }
            fn k_set_reg(&mut self, idx: usize, val: u32) {
                self.regs[idx] = val;
            }
            fn k_mem(&mut self) -> &[u8] {
                &self.mem
            }
            fn k_mem_mut(&mut self) -> &mut [u8] {
                &mut self.mem
            }
        }

        let this_va = 0x1c000u32;
        let heights_va = 0x1b000u32;
        let tex_rows_0 = 0x14000u32;
        let color_fb = 0x100000u32;
        let z_fb = 0x200000u32;
        let esp = 0x8000u32;

        // Test matrix: (clipped, zoom, has_walls, clip_rect [top,left,bottom,right], x_base, y_base)
        // Covers: zoom 3 (128px wide, ~70 rows -> 4 bands), prime clip heights (uneven bands),
        // tiny 3-row clipped sliver (< num_workers fallback), unclipped with walls, interleaved heap.
        let cases: &[(bool, u32, bool, [u16; 4], i32, i32)] = &[
            (false, 3, true, [0, 0, 300, 400], 80, 160),
            (true, 3, true, [111, 90, 148, 200], 80, 160), // 37 rows (prime) + X/Y clip + walls
            (true, 3, false, [100, 60, 173, 220], 80, 160), // 73 rows, no walls
            (true, 2, true, [140, 80, 143, 180], 80, 160), // 3 rows (< num_workers -> 1-core fallback)
            (false, 1, false, [0, 0, 300, 400], 40, 100),  // small zoom=1
        ];

        let floor_par_before = crate::iso_parallel::parallel_iso_stats().0;

        for &(clipped, zoom, has_walls, clip_rect, x_base, y_base) in cases {
            let init_mem = |mem: &mut [u8]| {
                mem.fill(0x5a);
                let pitch = 800u32; // 400 px * 2 bytes
                put_u32(mem, 0x6f0bbc, pitch);
                put_u16(mem, 0x6f0bc0, clip_rect[0]);
                put_u16(mem, 0x6f0bc2, clip_rect[1]);
                put_u16(mem, 0x6f0bc4, clip_rect[2]);
                put_u16(mem, 0x6f0bc6, clip_rect[3]);
                put_u32(mem, 0x6f0bcc, color_fb);
                put_u32(mem, 0x6f0bd0, z_fb);
                put_u32(mem, 0x6f0bd4, pitch);

                mem[heights_va as usize..heights_va as usize + 4].copy_from_slice(&[2, 5, 3, 1]);
                mem[(this_va + 0x0c) as usize..(this_va + 0x10) as usize]
                    .copy_from_slice(&[1, 14, 11, 4]);
                mem[(this_va + 0x360) as usize..(this_va + 0x364) as usize]
                    .copy_from_slice(&[1, 7, 15, 9]);
                put_u32(mem, (this_va + 0x18) as usize, 0x0456_0123);
                put_u32(mem, (this_va + 0x1c) as usize, 0x0abc_0789);
                put_u32(mem, (this_va + 0x4c) as usize, 16);
                put_u32(mem, (this_va + 0x70) as usize, tex_rows_0);
                put_u32(mem, (this_va + 0x78) as usize, tex_rows_0);
                put_u32(mem, (this_va + 0x7c) as usize, 16);
                put_u32(mem, (this_va + 0x370) as usize, if has_walls { 10 } else { 0 });
                put_u32(mem, (this_va + 0x374) as usize, 5);
                mem[(this_va + 0x378) as usize] = 0;
                put_u32(mem, (this_va + 0x37c) as usize, 0);

                // Interleaved texture rows straddling color_fb/z_fb.
                for r in 0..20usize {
                    let row_addr = if r < 10 {
                        0x10000u32 + (r as u32) * 512
                    } else {
                        0x300000u32 + ((r - 10) as u32) * 512
                    };
                    put_u32(mem, tex_rows_0 as usize + r * 4, row_addr);
                    for b in 0..512usize {
                        mem[row_addr as usize + b] = ((r * 17 + b * 7 + 3) & 0xff) as u8;
                    }
                }
                for col_idx in 0..32u32 {
                    let lp = this_va + 0xe0 + col_idx * 20;
                    let base_e = 0x30000 + col_idx * 120;
                    put_u32(mem, lp as usize, base_e);
                    put_u32(mem, (lp + 4) as usize, base_e + 120);
                    for ei in 0..3u32 {
                        let ep = (base_e + ei * 40) as usize;
                        put_u32(mem, ep + 0x04, [2, 7, 12][ei as usize]);
                        put_u32(mem, ep + 0x08, 7 + (col_idx % 5));
                        put_u32(mem, ep + 0x0c, col_idx % 3);
                        put_u32(mem, ep + 0x10, 0.45f32.to_bits());
                        put_u32(mem, ep + 0x14, 0);
                    }
                }

                put_u32(mem, esp as usize, 0xdead_beef);
                put_u32(mem, (esp + 4) as usize, x_base as u32);
                put_u32(mem, (esp + 8) as usize, y_base as u32);
                put_u32(mem, (esp + 12) as usize, heights_va);
                put_u32(mem, (esp + 16) as usize, zoom);
            };

            let mut h_single = MockHost {
                regs: [0u32; 16],
                mem: vec![0u8; 0x700000],
            };
            init_mem(&mut h_single.mem);
            h_single.regs[ECX] = this_va;
            h_single.regs[ESP] = esp;

            let mut h_par = MockHost {
                regs: h_single.regs,
                mem: h_single.mem.clone(),
            };

            crate::iso_parallel::set_parallel_iso_enabled(false);
            let rc_s = iso_floor_tile_whole(&mut h_single, clipped);
            crate::iso_parallel::set_parallel_iso_enabled(true);
            let rc_p = iso_floor_tile_whole(&mut h_par, clipped);
            crate::iso_parallel::set_parallel_iso_enabled(false);

            assert_eq!(rc_s, 1);
            assert_eq!(rc_p, 1);
            assert_eq!(h_single.regs, h_par.regs, "register mismatch for zoom={zoom} clipped={clipped}");
            assert_eq!(h_single.mem, h_par.mem, "bit-exact RAM mismatch for zoom={zoom} clipped={clipped}");
        }

        if crate::iso_parallel::pool_max_bands() >= 2 {
            assert!(
                crate::iso_parallel::parallel_iso_stats().0 > floor_par_before,
                "expected at least one parallel floor tile dispatch on multi-core host"
            );
        }
    }

    #[test]
    fn parallel_iso_sprite_zblit_bit_exact_parity() {
        let _guard = ParIsoGuard::lock();
        let mem_size = (BLEND + 32768 + 0x40000) as usize;
        let color_base = 0x10000u32;
        let z_base = 0x40000u32;
        let pal = 0x8000u32;
        let z_lut = 0x8400u32;
        let spr = 0x9000u32;
        let width = 48u32;
        let height = 37u32; // prime height -> uneven bands
        let stride = 128u32 * 2; // padded pitch > width * 2

        let build_mem = |h_rows: u32| -> Vec<u8> {
            let mut mem = vec![0u8; mem_size];
            for t1 in 0..32usize {
                for a in 0..32usize {
                    for b in 0..32usize {
                        let idx = ((a + (t1 << 5)) << 5) + b;
                        mem[BLEND as usize + idx] = ((a * 3 + b * 5) >> 3) as u8;
                    }
                }
            }
            for i in 0..256usize {
                put_u16(&mut mem, pal as usize + i * 2, ((i * 257) ^ 0x1357) as u16);
                put_u16(&mut mem, z_lut as usize + i * 2, (i as u16).wrapping_mul(7));
            }
            for y in 0..64u32 {
                for x in 0..128u32 {
                    put_u16(&mut mem, (color_base + y * stride + x * 2) as usize, ((x + y * 3) & 0xffff) as u16);
                    put_u16(&mut mem, (z_base + y * stride + x * 2) as usize, (120 + (x * 5 + y * 3) % 300) as u16);
                }
            }
            put_u16(&mut mem, spr as usize, width as u16);
            put_u16(&mut mem, spr as usize + 2, h_rows as u16);
            let mut p = (spr + 0x10) as usize;
            let mut y = 0u32;
            while y < h_rows {
                if y == 11 && y + 2 < h_rows {
                    // Empty row skip (0x8000 | 2)
                    put_u16(&mut mem, p, 0x8000 | 2);
                    p += 2;
                    y += 2;
                    continue;
                }
                let row_hdr_pos = p;
                p += 2;
                // Transparent skip 3 px
                put_u16(&mut mem, p, 0x6000 | 3);
                p += 2;
                // Opaque 20 px
                put_u16(&mut mem, p, 0x2000 | 20);
                p += 2;
                for i in 0..20u8 {
                    mem[p] = ((y as u8).wrapping_add(i * 3)) & 0x3f;
                    mem[p + 1] = ((y as u8).wrapping_mul(5).wrapping_add(i)) & 0xff;
                    p += 2;
                }
                // Alpha 15 px (odd count -> tests alignment padding)
                put_u16(&mut mem, p, 0x4000 | 15);
                p += 2;
                for i in 0..15u8 {
                    mem[p] = ((y as u8).wrapping_add(i * 2)) & 0x3f;
                    mem[p + 1] = (i * 11) & 0xff;
                    mem[p + 2] = [0, 7, 8, 64, 128, 247, 248, 255][(i as usize + y as usize) % 8];
                    p += 3;
                }
                mem[p] = 0; // alignment pad for odd count 15
                p += 1;
                let row_len = (p - row_hdr_pos) as u16;
                put_u16(&mut mem, row_hdr_pos, row_len);
                y += 1;
            }
            put_u16(&mut mem, p, 0xa000);
            mem
        };

        let spr_par_before = crate::iso_parallel::parallel_iso_stats().1;
        let test_configs: &[(u32, Option<(u32, u32, u32, u32)>)] = &[
            (height, None),                  // unclipped 48x37 (parallel)
            (height, Some((5, 3, 7, 4))),    // clipped 36x30 (parallel)
            (3, None),                       // tiny 3-row (< num_workers fallback)
        ];

        for &(h_rows, clip) in test_configs {
            let mut mem_s = build_mem(h_rows);
            let mut mem_p = mem_s.clone();

            crate::iso_parallel::set_parallel_iso_enabled(false);
            let ok_s = unsafe {
                iso_sprite_z_blit_whole_inner(
                    mem_s.as_mut_ptr(),
                    mem_s.len(),
                    color_base,
                    stride,
                    z_base,
                    stride,
                    spr,
                    pal,
                    25,
                    z_lut,
                    clip,
                )
            };
            crate::iso_parallel::set_parallel_iso_enabled(true);
            let ok_p = unsafe {
                iso_sprite_z_blit_whole_inner(
                    mem_p.as_mut_ptr(),
                    mem_p.len(),
                    color_base,
                    stride,
                    z_base,
                    stride,
                    spr,
                    pal,
                    25,
                    z_lut,
                    clip,
                )
            };
            crate::iso_parallel::set_parallel_iso_enabled(false);

            assert!(ok_s && ok_p);
            assert_eq!(mem_s, mem_p, "bit-exact sprite zblit mismatch for h={h_rows} clip={clip:?}");
        }

        if crate::iso_parallel::pool_max_bands() >= 2 {
            assert!(
                crate::iso_parallel::parallel_iso_stats().1 > spr_par_before,
                "expected at least one parallel sprite zblit dispatch on multi-core host"
            );
        }
    }

    #[test]
    fn parallel_iso_pool_recovers_after_band0_panic() {
        let active = 4usize.clamp(1, crate::iso_parallel::pool_max_bands());
        let res = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            crate::iso_parallel::dispatch_bands(active, &|b| {
                if b == 0 {
                    panic!("simulated band-0 panic");
                }
            });
        }));
        assert!(res.is_err(), "expected band-0 panic to propagate");

        // Subsequent dispatches must succeed cleanly without poisoned mutex panics.
        let sum = std::sync::atomic::AtomicUsize::new(0);
        crate::iso_parallel::dispatch_bands(active, &|b| {
            sum.fetch_add(b + 1, Ordering::Relaxed);
        });
        assert_eq!(sum.load(Ordering::Relaxed), active * (active + 1) / 2);
    }

    #[test]
    fn parallel_iso_sprite_zblit_rejects_z_stride_overflow_and_box_escape() {
        let _guard = ParIsoGuard::lock();
        let mem_size = (BLEND + 32768 + 0x40000) as usize;
        let color_base = 0x10000u32;
        let z_base = 0x40000u32;
        let pal = 0x8000u32;
        let z_lut = 0x8400u32;
        let spr = 0x9000u32;
        let width = 48u32;
        let height = 24u32;
        let color_stride = 256u32; // > width * 2
        let z_stride = 128u32; // < color_stride, still >= width * 2 (96)

        // Case 1: SPR2 stream uses 0x8000 skip-rows to escape past `height` (c_box/z_box).
        // Pre-scan must reject parallel dispatch (`scan_ok = false`) and fall back to 1-core.
        let mut mem_escape = vec![0u8; mem_size];
        put_u16(&mut mem_escape, spr as usize, width as u16);
        put_u16(&mut mem_escape, spr as usize + 2, height as u16);
        let mut p = (spr + 0x10) as usize;
        // Skip 20 rows, then emit 10 rows -> last rows exceed c_box_start + c_box.
        put_u16(&mut mem_escape, p, 0x8000 | 20);
        p += 2;
        for _ in 0..10 {
            let hdr = p;
            p += 2;
            put_u16(&mut mem_escape, p, 0x2000 | 8);
            p += 2 + 16;
            put_u16(&mut mem_escape, hdr, (p - hdr) as u16);
        }
        put_u16(&mut mem_escape, p, 0xa000);

        let par_before = crate::iso_parallel::parallel_iso_stats().1;
        crate::iso_parallel::set_parallel_iso_enabled(true);
        let ok_esc = unsafe {
            iso_sprite_z_blit_whole_inner(
                mem_escape.as_mut_ptr(),
                mem_escape.len(),
                color_base,
                color_stride,
                z_base,
                z_stride,
                spr,
                pal,
                0,
                z_lut,
                None,
            )
        };
        crate::iso_parallel::set_parallel_iso_enabled(false);
        assert!(ok_esc);
        assert_eq!(
            crate::iso_parallel::parallel_iso_stats().1,
            par_before,
            "stream escaping c_box/z_box must not dispatch in parallel"
        );

        // Case 2: Row writes past `width` (and past `z_stride`) while still `< color_stride`.
        // Parallel worker must detect `zp > row_z_hi` / `cp > row_c_hi` and return `false`
        // without writing into adjacent rows.
        let mut mem_wide = vec![0u8; mem_size];
        put_u16(&mut mem_wide, spr as usize, width as u16);
        put_u16(&mut mem_wide, spr as usize + 2, height as u16);
        let mut p = (spr + 0x10) as usize;
        for r in 0..height {
            let hdr = p;
            p += 2;
            if r == 12 {
                // Skip 70 px (= 140 bytes > z_stride=128, < color_stride=256) then write 4 px
                put_u16(&mut mem_wide, p, 0x6000 | 70);
                p += 2;
                put_u16(&mut mem_wide, p, 0x2000 | 4);
                p += 2 + 8;
            } else {
                put_u16(&mut mem_wide, p, 0x2000 | 4);
                p += 2 + 8;
            }
            put_u16(&mut mem_wide, hdr, (p - hdr) as u16);
        }
        put_u16(&mut mem_wide, p, 0xa000);

        crate::iso_parallel::set_parallel_iso_enabled(true);
        let ok_wide = unsafe {
            iso_sprite_z_blit_whole_inner(
                mem_wide.as_mut_ptr(),
                mem_wide.len(),
                color_base,
                color_stride,
                z_base,
                z_stride,
                spr,
                pal,
                0,
                z_lut,
                None,
            )
        };
        crate::iso_parallel::set_parallel_iso_enabled(false);
        if crate::iso_parallel::pool_max_bands() >= 2 {
            assert!(
                !ok_wide,
                "parallel worker must reject row write exceeding width/z_stride"
            );
        }
    }

    #[test]
    fn parallel_iso_zmask_draw_whole_bit_exact_parity() {
        let _guard = ParIsoGuard::lock();
        struct MockHost {
            regs: [u32; 16],
            mem: Vec<u8>,
        }
        impl KernelHost for MockHost {
            fn k_get_reg(&mut self, idx: usize) -> u32 {
                self.regs[idx]
            }
            fn k_set_reg(&mut self, idx: usize, val: u32) {
                self.regs[idx] = val;
            }
            fn k_mem(&mut self) -> &[u8] {
                &self.mem
            }
            fn k_mem_mut(&mut self) -> &mut [u8] {
                &mut self.mem
            }
        }

        const MASK_BUF: u32 = 0x6c76a8;
        let esp = 0x8000u32;
        let color_spr = 0x10000u32;
        let mask_spr = 0x10040u32;
        let clip_rect = 0x10080u32;
        let draw_ctx = 0x10100u32;
        let z_table_obj = 0x10200u32;
        let row_tbl = 0x10300u32;
        let pal_base = 0x11000u32;
        let src_z_row = 0x12000u32;
        let mask_stream = 0x14000u32;
        let color_stream = 0x20000u32;
        let dst_color = 0x40000u32;
        let dst_z = 0x80000u32;

        let width = 48i32;
        let height = 37i32; // prime height -> uneven bands
        let stride_px = 64i32;

        let build_host = |clip: [i32; 4], total_h: i32| -> MockHost {
            let mut mem = vec![0u8; 0x700000];
            // Initialize MASK_BUF to 0xff (real Sims.exe invariant)
            mem[MASK_BUF as usize..MASK_BUF as usize + 4096].fill(0xff);
            for i in 0..256usize {
                put_u16(&mut mem, pal_base as usize + i * 2, ((i * 131) ^ 0x2468) as u16);
            }
            for x in 0..64usize {
                put_u16(&mut mem, src_z_row as usize + x * 2, (50 + x * 3) as u16);
            }
            for r in 0..128usize {
                put_u16(&mut mem, row_tbl as usize + r * 2, (r * 2) as u16);
            }
            for y in 0..64usize {
                for x in 0..64usize {
                    let off = (y * stride_px as usize + x) * 2;
                    put_u16(&mut mem, dst_color as usize + off, ((x * 7 + y * 13) & 0xffff) as u16);
                    put_u16(&mut mem, dst_z as usize + off, (100 + (x * 5 + y) % 120) as u16);
                }
            }

            // Encode `total_h` SPR2 rows into mask_stream & color_stream (mixing cmd 1/2/3/4/9).
            let mut mp = mask_stream as usize;
            let mut cp = color_stream as usize;
            let mut r = 0i32;
            while r < total_h {
                if r == 10 && r + 2 < total_h {
                    // 2 empty rows via cmd 9
                    mem[mp] = 9;
                    mem[mp + 1] = 2;
                    mp += 2;
                    mem[cp] = 9;
                    mem[cp + 1] = 2;
                    cp += 2;
                    r += 2;
                    continue;
                }
                // Row start (cmd 4)
                mem[mp] = 4;
                mem[mp + 1] = 0;
                mp += 2;
                mem[cp] = 4;
                mem[cp + 1] = 0;
                cp += 2;
                // Skip 4 px (cmd 1)
                mem[mp] = 1;
                mem[mp + 1] = 4;
                mp += 2;
                mem[cp] = 1;
                mem[cp + 1] = 4;
                cp += 2;
                // Literal 36 px (cmd 3)
                mem[mp] = 3;
                mem[mp + 1] = 36;
                mp += 2;
                for x in 0..36usize {
                    mem[mp + x] = if (x + r as usize) % 5 == 0 { 0xff } else { 0x00 };
                }
                mp += 36;
                mem[cp] = 3;
                mem[cp + 1] = 36;
                cp += 2;
                for x in 0..36usize {
                    mem[cp + x] = ((r as usize * 7 + x * 3) & 0xff) as u8;
                }
                cp += 36;
                r += 1;
            }
            // EOF (cmd 5)
            mem[mp] = 5;
            mem[mp + 1] = 0;
            mem[cp] = 5;
            mem[cp + 1] = 0;

            // Populate Spr2 structs (vtable = SPR2_VTABLE_VA)
            put_u32(&mut mem, mask_spr as usize, SPR2_VTABLE_VA);
            put_u32(&mut mem, (mask_spr + 0x08) as usize, mask_stream);
            put_u32(&mut mem, (mask_spr + 0x0c) as usize, 0);
            put_u32(&mut mem, (mask_spr + 0x14) as usize, 0);

            put_u32(&mut mem, color_spr as usize, SPR2_VTABLE_VA);
            put_u32(&mut mem, (color_spr + 0x08) as usize, color_stream);
            put_u32(&mut mem, (color_spr + 0x0c) as usize, 0);
            put_u32(&mut mem, (color_spr + 0x10) as usize, pal_base);
            put_u32(&mut mem, (color_spr + 0x14) as usize, 0);

            for (i, &v) in clip.iter().enumerate() {
                put_u32(&mut mem, clip_rect as usize + i * 4, v as u32);
            }
            put_u32(&mut mem, (draw_ctx + 0x20) as usize, 2); // zoom = 2
            put_u32(&mut mem, (draw_ctx + 0x24) as usize, 80); // ctx_y_off
            put_u32(&mut mem, (draw_ctx + 0x28) as usize, 10); // ctx_z_add
            put_u32(&mut mem, (draw_ctx + 0x44) as usize, z_table_obj);
            put_u32(&mut mem, (z_table_obj + 4 + (3 - 2) * 4) as usize, row_tbl);

            put_u32(&mut mem, esp as usize, 0x1234_5678);
            put_u32(&mut mem, (esp + 0x08) as usize, 5); // y_init
            put_u32(&mut mem, (esp + 0x0c) as usize, width as u32);
            put_u32(&mut mem, (esp + 0x10) as usize, total_h as u32);
            put_u32(&mut mem, (esp + 0x14) as usize, color_spr);
            put_u32(&mut mem, (esp + 0x18) as usize, mask_spr);
            put_u32(&mut mem, (esp + 0x1c) as usize, dst_color);
            put_u32(&mut mem, (esp + 0x20) as usize, stride_px as u32);
            put_u32(&mut mem, (esp + 0x24) as usize, dst_z);
            put_u32(&mut mem, (esp + 0x28) as usize, stride_px as u32);
            put_u32(&mut mem, (esp + 0x2c) as usize, clip_rect);
            put_u32(&mut mem, (esp + 0x30) as usize, src_z_row);
            put_u32(&mut mem, (esp + 0x34) as usize, draw_ctx);
            put_u32(&mut mem, (esp + 0x38) as usize, 15); // z_offset

            let mut regs = [0u32; 16];
            regs[ESP] = esp;
            MockHost { regs, mem }
        };

        let zmask_par_before = crate::iso_parallel::parallel_iso_stats().2;
        let cases: &[([i32; 4], i32)] = &[
            ([0, 0, 0, 0], height),      // full 48x37 (parallel)
            ([5, 3, 6, 4], height),      // clipped 37x30 (parallel)
            ([0, 0, 0, 0], 3),           // tiny 3-row (< num_workers fallback)
        ];

        for &(clip, h) in cases {
            let mut h_s = build_host(clip, h);
            let mut h_p = MockHost {
                regs: h_s.regs,
                mem: h_s.mem.clone(),
            };

            crate::iso_parallel::set_parallel_iso_enabled(false);
            let rc_s = iso_z_mask_draw_whole(&mut h_s);
            crate::iso_parallel::set_parallel_iso_enabled(true);
            let rc_p = iso_z_mask_draw_whole(&mut h_p);
            crate::iso_parallel::set_parallel_iso_enabled(false);

            assert_eq!(rc_s, 1);
            assert_eq!(rc_p, 1);
            assert_eq!(h_s.regs, h_p.regs);
            let fb_len = (64 * stride_px as usize) * 2;
            assert_eq!(
                &h_s.mem[dst_color as usize..dst_color as usize + fb_len],
                &h_p.mem[dst_color as usize..dst_color as usize + fb_len],
                "dst_color mismatch for clip={clip:?} h={h}"
            );
            assert_eq!(
                &h_s.mem[dst_z as usize..dst_z as usize + fb_len],
                &h_p.mem[dst_z as usize..dst_z as usize + fb_len],
                "dst_z mismatch for clip={clip:?} h={h}"
            );
            assert_eq!(
                &h_s.mem[mask_spr as usize..mask_spr as usize + 0x18],
                &h_p.mem[mask_spr as usize..mask_spr as usize + 0x18],
                "mask_spr state mismatch"
            );
            assert_eq!(
                &h_s.mem[color_spr as usize..color_spr as usize + 0x18],
                &h_p.mem[color_spr as usize..color_spr as usize + 0x18],
                "color_spr state mismatch"
            );
            assert_eq!(
                &h_s.mem[MASK_BUF as usize..MASK_BUF as usize + 4096],
                &h_p.mem[MASK_BUF as usize..MASK_BUF as usize + 4096],
                "MASK_BUF must remain 0xff"
            );
        }

        if crate::iso_parallel::pool_max_bands() >= 2 {
            assert!(
                crate::iso_parallel::parallel_iso_stats().2 > zmask_par_before,
                "expected at least one parallel zmask dispatch on multi-core host"
            );
        }
    }

    /// Real-hardware A/B benchmark (`--ignored bench_parallel_iso_ab_hardware --nocapture`)
    /// simulating 100 Lot frames with the exact per-frame call distribution from
    /// `build_cache/r36h_m22_wasm2c_profile.log` (68x op=44, 4x op=43, 32x op=41, 16x op=29, 6x op=28)
    /// using an ABBA interleaved protocol to eliminate cache & thermal bias.
    #[test]
    #[ignore]
    fn bench_parallel_iso_ab_hardware() {
        let _guard = ParIsoGuard::lock();
        struct MockHost {
            regs: [u32; 16],
            mem: Vec<u8>,
        }
        impl KernelHost for MockHost {
            fn k_get_reg(&mut self, idx: usize) -> u32 {
                self.regs[idx]
            }
            fn k_set_reg(&mut self, idx: usize, val: u32) {
                self.regs[idx] = val;
            }
            fn k_mem(&mut self) -> &[u8] {
                &self.mem
            }
            fn k_mem_mut(&mut self) -> &mut [u8] {
                &mut self.mem
            }
        }

        // 800x600 RGB565 color + Z framebuffers (1600 bytes/row, exact Sims 1 layout)
        const MASK_BUF: u32 = 0x6c76a8;
        let pitch_px = 800u32;
        let pitch_b = pitch_px * 2;
        let color_fb = 0x100000u32;
        let z_fb = 0x300000u32;
        let this_va = 0x1c000u32;
        let heights_va = 0x1b000u32;
        let tex_rows_0 = 0x14000u32;
        let esp = 0x8000u32;

        // Sprite zblit addresses
        let pal = 0x20000u32;
        let z_lut = 0x20400u32;
        let spr_64x64 = 0x22000u32;
        let spr_64x96 = 0x50000u32;

        // ZMask addresses
        let color_spr = 0x10000u32;
        let mask_spr = 0x10040u32;
        let clip_rect = 0x10080u32;
        let draw_ctx = 0x10100u32;
        let z_table_obj = 0x10200u32;
        let row_tbl = 0x10300u32;
        let src_z_row = 0x12000u32;
        let mask_stream = 0x80000u32;
        let color_stream = 0x90000u32;

        let mut h = MockHost {
            regs: [0u32; 16],
            mem: vec![0u8; 0x700000],
        };
        let mem = &mut h.mem;
        mem[MASK_BUF as usize..MASK_BUF as usize + 4096].fill(0xff);

        // Floor globals (800x600)
        put_u32(mem, 0x6f0bbc, pitch_b);
        put_u16(mem, 0x6f0bc0, 0);
        put_u16(mem, 0x6f0bc2, 0);
        put_u16(mem, 0x6f0bc4, 600);
        put_u16(mem, 0x6f0bc6, 800);
        put_u32(mem, 0x6f0bcc, color_fb);
        put_u32(mem, 0x6f0bd0, z_fb);
        put_u32(mem, 0x6f0bd4, pitch_b);

        mem[heights_va as usize..heights_va as usize + 4].copy_from_slice(&[2, 5, 3, 1]);
        mem[(this_va + 0x0c) as usize..(this_va + 0x10) as usize].copy_from_slice(&[1, 14, 11, 4]);
        mem[(this_va + 0x360) as usize..(this_va + 0x364) as usize].copy_from_slice(&[1, 7, 15, 9]);
        put_u32(mem, (this_va + 0x18) as usize, 0x0456_0123);
        put_u32(mem, (this_va + 0x1c) as usize, 0x0abc_0789);
        put_u32(mem, (this_va + 0x4c) as usize, 16);
        put_u32(mem, (this_va + 0x70) as usize, tex_rows_0);
        put_u32(mem, (this_va + 0x78) as usize, tex_rows_0);
        put_u32(mem, (this_va + 0x7c) as usize, 16);
        put_u32(mem, (this_va + 0x370) as usize, 0); // pure floor tile (no walls)
        put_u32(mem, (this_va + 0x374) as usize, 5);
        mem[(this_va + 0x378) as usize] = 0;
        put_u32(mem, (this_va + 0x37c) as usize, 0);

        for r in 0..20usize {
            let row_addr = 0x600000u32 + (r as u32) * 512;
            put_u32(mem, tex_rows_0 as usize + r * 4, row_addr);
            for b in 0..512usize {
                mem[row_addr as usize + b] = ((r * 17 + b * 7 + 3) & 0xff) as u8;
            }
        }
        for col_idx in 0..32u32 {
            let lp = this_va + 0xe0 + col_idx * 20;
            let base_e = 0x620000 + col_idx * 120;
            put_u32(mem, lp as usize, base_e);
            put_u32(mem, (lp + 4) as usize, base_e + 120);
            for ei in 0..3u32 {
                let ep = (base_e + ei * 40) as usize;
                put_u32(mem, ep + 0x04, [2, 7, 12][ei as usize]);
                put_u32(mem, ep + 0x08, 6);
                put_u32(mem, ep + 0x0c, 0);
                put_u32(mem, ep + 0x10, 0.5f32.to_bits());
                put_u32(mem, ep + 0x14, 0);
            }
        }

        // BLEND, pal, z_lut
        for i in 0..32768usize {
            mem[BLEND as usize + i] = (i & 31) as u8;
        }
        for i in 0..256usize {
            put_u16(mem, pal as usize + i * 2, ((i * 257) ^ 0x1357) as u16);
            put_u16(mem, z_lut as usize + i * 2, (i as u16).wrapping_mul(5));
        }

        let build_spr = |mem: &mut [u8], spr_addr: u32, w: u32, ht: u32| {
            put_u16(mem, spr_addr as usize, w as u16);
            put_u16(mem, spr_addr as usize + 2, ht as u16);
            let mut p = (spr_addr + 0x10) as usize;
            for y in 0..ht {
                let hdr = p;
                p += 2;
                put_u16(mem, p, 0x2000 | 40);
                p += 2;
                for x in 0..40u8 {
                    mem[p] = ((y as u8).wrapping_add(x)) & 0x3f;
                    mem[p + 1] = (x * 5) & 0xff;
                    p += 2;
                }
                put_u16(mem, p, 0x4000 | 16);
                p += 2;
                for x in 0..16u8 {
                    mem[p] = ((y as u8).wrapping_add(x)) & 0x3f;
                    mem[p + 1] = (x * 7) & 0xff;
                    mem[p + 2] = 128;
                    p += 3;
                }
                let rlen = (p - hdr) as u16;
                put_u16(mem, hdr, rlen);
            }
            put_u16(mem, p, 0xa000);
        };
        build_spr(mem, spr_64x64, 64, 64);
        build_spr(mem, spr_64x96, 64, 96);

        // Build 48x64 ZMask sprite stream
        for x in 0..64usize {
            put_u16(mem, src_z_row as usize + x * 2, (50 + x * 2) as u16);
        }
        for r in 0..128usize {
            put_u16(mem, row_tbl as usize + r * 2, (r * 2) as u16);
        }
        let mut mp = mask_stream as usize;
        let mut cp = color_stream as usize;
        for r in 0..64usize {
            mem[mp] = 4;
            mem[mp + 1] = 0;
            mp += 2;
            mem[cp] = 4;
            mem[cp + 1] = 0;
            cp += 2;
            mem[mp] = 3;
            mem[mp + 1] = 48;
            mp += 2;
            for x in 0..48usize {
                mem[mp + x] = if (x + r) % 4 == 0 { 0xff } else { 0x00 };
            }
            mp += 48;
            mem[cp] = 3;
            mem[cp + 1] = 48;
            cp += 2;
            for x in 0..48usize {
                mem[cp + x] = ((r * 7 + x * 3) & 0xff) as u8;
            }
            cp += 48;
        }
        mem[mp] = 5;
        mem[mp + 1] = 0;
        mem[cp] = 5;
        mem[cp + 1] = 0;
        put_u32(mem, (draw_ctx + 0x20) as usize, 2);
        put_u32(mem, (draw_ctx + 0x24) as usize, 80);
        put_u32(mem, (draw_ctx + 0x28) as usize, 10);
        put_u32(mem, (draw_ctx + 0x44) as usize, z_table_obj);
        put_u32(mem, (z_table_obj + 4 + (3 - 2) * 4) as usize, row_tbl);

        let run_frames = |h: &mut MockHost, par: bool, frames: usize| -> (f64, f64, f64, f64, f64) {
            crate::iso_parallel::set_parallel_iso_enabled(par);
            let mut t44 = 0u128;
            let mut t43 = 0u128;
            let mut t41 = 0u128;
            let mut t29 = 0u128;
            let mut t28 = 0u128;

            for f in 0..frames {
                // 68x op=44 (IsoFloorTileClipped, zoom=3)
                let t0 = Instant::now();
                for i in 0..68usize {
                    let x = 64 + ((i * 37 + f * 13) % 580) as u32;
                    let y = 120 + ((i * 29 + f * 7) % 360) as u32;
                    put_u32(&mut h.mem, esp as usize, 0xdead_beef);
                    put_u32(&mut h.mem, (esp + 4) as usize, x);
                    put_u32(&mut h.mem, (esp + 8) as usize, y);
                    put_u32(&mut h.mem, (esp + 12) as usize, heights_va);
                    put_u32(&mut h.mem, (esp + 16) as usize, 3);
                    h.regs[ECX] = this_va;
                    h.regs[ESP] = esp;
                    assert_eq!(iso_floor_tile_whole(h, true), 1);
                }
                t44 += t0.elapsed().as_nanos();

                // 4x op=43 (IsoFloorTileUnclipped, zoom=3)
                let t0 = Instant::now();
                for i in 0..4usize {
                    let x = 120 + ((i * 110) % 450) as u32;
                    let y = 180 + ((i * 70) % 260) as u32;
                    put_u32(&mut h.mem, esp as usize, 0xdead_beef);
                    put_u32(&mut h.mem, (esp + 4) as usize, x);
                    put_u32(&mut h.mem, (esp + 8) as usize, y);
                    put_u32(&mut h.mem, (esp + 12) as usize, heights_va);
                    put_u32(&mut h.mem, (esp + 16) as usize, 3);
                    h.regs[ECX] = this_va;
                    h.regs[ESP] = esp;
                    assert_eq!(iso_floor_tile_whole(h, false), 1);
                }
                t43 += t0.elapsed().as_nanos();

                // 32x op=41 (IsoZMaskDrawWhole, 48x64)
                let t0 = Instant::now();
                for i in 0..32usize {
                    put_u32(&mut h.mem, mask_spr as usize, SPR2_VTABLE_VA);
                    put_u32(&mut h.mem, (mask_spr + 0x08) as usize, mask_stream);
                    put_u32(&mut h.mem, (mask_spr + 0x0c) as usize, 0);
                    put_u32(&mut h.mem, (mask_spr + 0x14) as usize, 0);
                    put_u32(&mut h.mem, color_spr as usize, SPR2_VTABLE_VA);
                    put_u32(&mut h.mem, (color_spr + 0x08) as usize, color_stream);
                    put_u32(&mut h.mem, (color_spr + 0x0c) as usize, 0);
                    put_u32(&mut h.mem, (color_spr + 0x10) as usize, pal);
                    put_u32(&mut h.mem, (color_spr + 0x14) as usize, 0);
                    for j in 0..4usize {
                        put_u32(&mut h.mem, clip_rect as usize + j * 4, 0);
                    }
                    let y_off = ((i * 17) % 400) as u32;
                    let x_off = ((i * 23) % 700) as u32;
                    let dc = color_fb + y_off * pitch_b + x_off * 2;
                    let dz = z_fb + y_off * pitch_b + x_off * 2;
                    put_u32(&mut h.mem, esp as usize, 0x1234_5678);
                    put_u32(&mut h.mem, (esp + 0x08) as usize, 5);
                    put_u32(&mut h.mem, (esp + 0x0c) as usize, 48);
                    put_u32(&mut h.mem, (esp + 0x10) as usize, 64);
                    put_u32(&mut h.mem, (esp + 0x14) as usize, color_spr);
                    put_u32(&mut h.mem, (esp + 0x18) as usize, mask_spr);
                    put_u32(&mut h.mem, (esp + 0x1c) as usize, dc);
                    put_u32(&mut h.mem, (esp + 0x20) as usize, pitch_px);
                    put_u32(&mut h.mem, (esp + 0x24) as usize, dz);
                    put_u32(&mut h.mem, (esp + 0x28) as usize, pitch_px);
                    put_u32(&mut h.mem, (esp + 0x2c) as usize, clip_rect);
                    put_u32(&mut h.mem, (esp + 0x30) as usize, src_z_row);
                    put_u32(&mut h.mem, (esp + 0x34) as usize, draw_ctx);
                    put_u32(&mut h.mem, (esp + 0x38) as usize, 15);
                    h.regs[ESP] = esp;
                    assert_eq!(iso_z_mask_draw_whole(h), 1);
                }
                t41 += t0.elapsed().as_nanos();

                // 16x op=29 (IsoSpriteZBlitClipped, 64x64)
                let t0 = Instant::now();
                for i in 0..16usize {
                    let y_off = ((i * 29) % 450) as u32;
                    let x_off = ((i * 41) % 700) as u32;
                    let dc = color_fb + y_off * pitch_b + x_off * 2;
                    let dz = z_fb + y_off * pitch_b + x_off * 2;
                    assert!(unsafe {
                        iso_sprite_z_blit_whole_inner(
                            h.mem.as_mut_ptr(),
                            h.mem.len(),
                            dc,
                            pitch_b,
                            dz,
                            pitch_b,
                            spr_64x64,
                            pal,
                            20,
                            z_lut,
                            Some((2, 2, 2, 2)),
                        )
                    });
                }
                t29 += t0.elapsed().as_nanos();

                // 6x op=28 (IsoSpriteZBlitWhole, 64x96)
                let t0 = Instant::now();
                for i in 0..6usize {
                    let y_off = ((i * 53) % 450) as u32;
                    let x_off = ((i * 97) % 700) as u32;
                    let dc = color_fb + y_off * pitch_b + x_off * 2;
                    let dz = z_fb + y_off * pitch_b + x_off * 2;
                    assert!(unsafe {
                        iso_sprite_z_blit_whole_inner(
                            h.mem.as_mut_ptr(),
                            h.mem.len(),
                            dc,
                            pitch_b,
                            dz,
                            pitch_b,
                            spr_64x96,
                            pal,
                            20,
                            z_lut,
                            None,
                        )
                    });
                }
                t28 += t0.elapsed().as_nanos();
            }

            let d = (frames as f64) * 1e6;
            (t44 as f64 / d, t43 as f64 / d, t41 as f64 / d, t29 as f64 / d, t28 as f64 / d)
        };

        // Warmup (both 1-core and 4-core)
        let _ = run_frames(&mut h, false, 10);
        let _ = run_frames(&mut h, true, 10);

        // ABBA interleaved 100-frame benchmark
        let a1 = run_frames(&mut h, false, 100);
        let b1 = run_frames(&mut h, true, 100);
        let b2 = run_frames(&mut h, true, 100);
        let a2 = run_frames(&mut h, false, 100);

        let avg = |x: (f64, f64, f64, f64, f64), y: (f64, f64, f64, f64, f64)| {
            (
                (x.0 + y.0) * 0.5,
                (x.1 + y.1) * 0.5,
                (x.2 + y.2) * 0.5,
                (x.3 + y.3) * 0.5,
                (x.4 + y.4) * 0.5,
            )
        };
        let a = avg(a1, a2);
        let b = avg(b1, b2);
        let a_tot = a.0 + a.1 + a.2 + a.3 + a.4;
        let b_tot = b.0 + b.1 + b.2 + b.3 + b.4;
        let pct = (a_tot - b_tot) / a_tot * 100.0;

        println!("=== ABBA Hardware Iso Benchmark (200 frames each, bands={}) ===", crate::iso_parallel::pool_max_bands());
        println!("  op=44 FloorClipped  (68/f): 1-core={:.3} ms/f ({:.1} us/c) | 4-core={:.3} ms/f ({:.1} us/c) | {:+.1}%", a.0, a.0*1000.0/68.0, b.0, b.0*1000.0/68.0, (a.0-b.0)/a.0*100.0);
        println!("  op=43 FloorUnclip   ( 4/f): 1-core={:.3} ms/f ({:.1} us/c) | 4-core={:.3} ms/f ({:.1} us/c) | {:+.1}%", a.1, a.1*1000.0/4.0, b.1, b.1*1000.0/4.0, (a.1-b.1)/a.1*100.0);
        println!("  op=41 ZMaskDraw     (32/f): 1-core={:.3} ms/f ({:.1} us/c) | 4-core={:.3} ms/f ({:.1} us/c) | {:+.1}%", a.2, a.2*1000.0/32.0, b.2, b.2*1000.0/32.0, (a.2-b.2)/a.2*100.0);
        println!("  op=29 SprZBlitClip  (16/f): 1-core={:.3} ms/f ({:.1} us/c) | 4-core={:.3} ms/f ({:.1} us/c) | {:+.1}%", a.3, a.3*1000.0/16.0, b.3, b.3*1000.0/16.0, (a.3-b.3)/a.3*100.0);
        println!("  op=28 SprZBlitWhole ( 6/f): 1-core={:.3} ms/f ({:.1} us/c) | 4-core={:.3} ms/f ({:.1} us/c) | {:+.1}%", a.4, a.4*1000.0/6.0, b.4, b.4*1000.0/6.0, (a.4-b.4)/a.4*100.0);
        println!("  TOTAL (126 calls/f)       : 1-core={:.3} ms/f | 4-core={:.3} ms/f | reduction={:+.1}%", a_tot, b_tot, pct);
        let (pf, ps, pz, pfb) = crate::iso_parallel::parallel_iso_stats();
        println!("  ParallelIso stats: floor_par={pf}, sprite_par={ps}, zmask_par={pz}, small_1core={pfb}");
    }
}
