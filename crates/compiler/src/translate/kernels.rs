//! Recognized Complete Collection routines, compiled into the guest-memory module.
//! Guards leave the original translation available for unusual/faulting inputs.
use super::{
    abi,
    emit_flags::flag_logic,
    emit_helpers::{i32c, i64c, local_get, local_set, reg, set_reg, Seq},
    layout::{A, B, RES, T1, T2, T3},
};
use crate::{guestmem::GuestMem, wasm::opcodes::Op};

pub(super) enum Kernel {
    Compositor565,
    StringHash,
    Geometry,
    RectScan,
    Rle8Blit,
    BitmapFont,
    Ftol,
    BucketScan,
    Mp3DecodeFrame,
    Mp3Deinterleave,
    IsoFloorSpan,
    HashIterNext,
    IsoWallCols,
    IsoMaskedSpan,
    IsoPalSpanUnclipped,
    IsoPalSpanClipped,
    CacheGcSweep,
    IsoSpriteZBlit,
    Mp3Reinterleave,
    PacodeMat3x3,
    Spr2PalSpan,
    VecScanU32,
    RotTileQuad,
    RotTileByte,
    HashClearSkipNull,
    Stride68Scan,
    BinSearch40,
    IsoZMaskSpan,
    IsoShadowSpan,
    EaXaDecodeMono,
    EaXaStepMono,
    VertexAabb,
    IsoUvSpan,
    Entry32VecFind,
    TrieStringMatch,
    HashIterNext2,
    IsoBoundsSearch,
    CrtFloor,
    IsoTileLightAvg,
    IsoTileFlagCheck,
    Spr2RowSkip,
    HashFind32,
    PtrArrayFind18,
    VecContainsU32,
    IsoSpriteZBlitWhole,
    Pass0DrawSkip,
    HouseViewerSmoothPan,
    Spr2DecodeRow,
    IsoWallFlagsRot,
    IsoProjectScreenYZ,
    IsoTileToScreen,
    IsoSubtileToScreen,
    Aabb8CornerProject,
    IsoProjectToDrawCtx,
    IsoPosSetupAndProject,
    IsoFloorLightLookup,
    IsoFloorTileSkip,
    IsoFloorTileUnclipped,
    IsoFloorTileClipped,
    AlphaBlendLutInit,
    GraphicSystemUpdateScreen,
}

mod compositor;
mod fast_leaf;
mod geometry;
mod hash;

impl Kernel {
    pub(super) fn sequence_end(&self, address: u32) -> Option<u32> {
        match self {
            Self::Compositor565 => compositor::sequence_end(address),
            Self::Geometry => geometry::sequence_end(address),
            _ => None,
        }
    }

    pub(super) fn sequence(
        &self,
        instructions: &[&crate::x86::types::Insn],
        context: &super::emit::EmitCtx,
    ) -> Option<super::emit_fpu::runs::Run> {
        match self {
            Self::Compositor565 => compositor::emit(instructions, context),
            Self::Geometry => geometry::emit(instructions, context),
            _ => None,
        }
    }

    pub(super) fn emit(
        &self,
        address: u32,
        context: &super::emit::EmitCtx,
        depth: i32,
        native_kernel: Option<u32>,
    ) -> Option<Seq> {
        if let Some(nk) = native_kernel {
            if let Some(code) = self.emit_native(address, context, depth, nk) {
                return Some(code);
            }
        }
        match self {
            Self::Compositor565 => compositor::loop_kernel(address, context, depth),
            Self::StringHash => hash::emit(address, context, depth),
            Self::Geometry
            | Self::RectScan
            | Self::Rle8Blit
            | Self::BitmapFont
            | Self::Ftol
            | Self::BucketScan
            | Self::Mp3DecodeFrame
            | Self::Mp3Deinterleave
            | Self::IsoFloorSpan
            | Self::HashIterNext
            | Self::IsoWallCols
            | Self::IsoMaskedSpan
            | Self::IsoPalSpanUnclipped
            | Self::IsoPalSpanClipped
            | Self::CacheGcSweep
            | Self::IsoSpriteZBlit
            | Self::Mp3Reinterleave
            | Self::PacodeMat3x3
            | Self::Spr2PalSpan
            | Self::VecScanU32
            | Self::RotTileQuad
            | Self::RotTileByte
            | Self::HashClearSkipNull
            | Self::Stride68Scan
            | Self::BinSearch40
            | Self::IsoZMaskSpan
            | Self::IsoShadowSpan
            | Self::EaXaDecodeMono
            | Self::EaXaStepMono
            | Self::VertexAabb
            | Self::IsoUvSpan
            | Self::Entry32VecFind
            | Self::TrieStringMatch
            | Self::HashIterNext2
            | Self::IsoBoundsSearch
            | Self::CrtFloor
            | Self::IsoTileLightAvg
            | Self::IsoTileFlagCheck
            | Self::Spr2RowSkip
            | Self::HashFind32
            | Self::PtrArrayFind18
            | Self::VecContainsU32
            | Self::IsoSpriteZBlitWhole
            | Self::Pass0DrawSkip
            | Self::HouseViewerSmoothPan
            | Self::Spr2DecodeRow
            | Self::IsoWallFlagsRot
            | Self::IsoProjectScreenYZ
            | Self::IsoTileToScreen
            | Self::IsoSubtileToScreen
            | Self::Aabb8CornerProject
            | Self::IsoProjectToDrawCtx
            | Self::IsoPosSetupAndProject
            | Self::IsoFloorLightLookup
            | Self::IsoFloorTileSkip
            | Self::IsoFloorTileUnclipped
            | Self::IsoFloorTileClipped
            | Self::AlphaBlendLutInit
            | Self::GraphicSystemUpdateScreen => None,
        }
    }

    fn emit_native(
        &self,
        address: u32,
        context: &super::emit::EmitCtx,
        depth: i32,
        nk_import: u32,
    ) -> Option<Seq> {
        let checkpointed = context.block_trace.is_some();
        let emit_span_call = |op: i32, successor: i32| -> Seq {
            let mut code = vec![Op::BLOCK, 0x40];
            // Call env.nativeKernel(op, budget_or_max, 0, 0) -> consumed_ticks (0 = fallback)
            code.extend(i32c(op));
            if checkpointed {
                code.extend(reg(super::scheduling::CHECKPOINT_BUDGET_GLOBAL));
            } else {
                code.extend(i32c(i32::MAX));
            }
            code.extend(i32c(0));
            code.extend(i32c(0));
            code.push(Op::CALL);
            code.extend(crate::wasm::leb::uleb(nk_import));
            code.extend(local_set(T1));
            code.extend(local_get(T1));
            code.extend([Op::I32_EQZ, Op::BR_IF, 0]);
            if checkpointed {
                code.extend(set_reg(
                    super::scheduling::CHECKPOINT_BUDGET_GLOBAL,
                    binary(
                        reg(super::scheduling::CHECKPOINT_BUDGET_GLOBAL),
                        binary(local_get(T1), i32c(1), Op::I32_SUB),
                        Op::I32_SUB,
                    ),
                ));
            }
            code.extend(i32c(successor));
            code.extend(local_set(super::layout::NEXT));
            code.push(Op::BR);
            code.extend(crate::wasm::leb::uleb(depth as u32 + 1));
            code.push(Op::END);
            code
        };

        let emit_whole_func_call = |op: i32| -> Seq {
            let mut code = vec![Op::BLOCK, 0x40];
            code.extend(i32c(op));
            code.extend(i32c(0));
            code.extend(i32c(0));
            code.extend(i32c(0));
            code.push(Op::CALL);
            code.extend(crate::wasm::leb::uleb(nk_import));
            code.extend([Op::I32_EQZ, Op::BR_IF, 0, Op::RETURN, Op::END]);
            code
        };

        let emit_block_jump_call = |op: i32, successor: i32| -> Seq {
            let mut code = vec![Op::BLOCK, 0x40];
            code.extend(i32c(op));
            code.extend(i32c(0));
            code.extend(i32c(0));
            code.extend(i32c(0));
            code.push(Op::CALL);
            code.extend(crate::wasm::leb::uleb(nk_import));
            code.extend([Op::I32_EQZ, Op::BR_IF, 0]);
            code.extend(i32c(successor));
            code.extend(local_set(super::layout::NEXT));
            code.push(Op::BR);
            code.extend(crate::wasm::leb::uleb(depth as u32 + 1));
            code.push(Op::END);
            code
        };

        let emit_observer_call = |op: i32| -> Seq {
            let mut code = Vec::new();
            code.extend(i32c(op));
            code.extend(i32c(0));
            code.extend(i32c(0));
            code.extend(i32c(0));
            code.push(Op::CALL);
            code.extend(crate::wasm::leb::uleb(nk_import));
            code.push(Op::DROP);
            code
        };

        match self {
            Self::Compositor565 => match address {
                0x499c44 => Some(emit_span_call(1, *context.id.get(&0x499cd9)?)),
                0x498830 => Some(emit_whole_func_call(7)),
                0x49892f => Some(emit_span_call(2, *context.id.get(&0x4989c4)?)),
                0x4989ff => Some(emit_span_call(3, *context.id.get(&0x498aa3)?)),
                _ => None,
            },
            Self::RectScan => {
                let op = match address {
                    0x469792 => 5,
                    0x4697dd => 6,
                    _ => return None,
                };
                Some(emit_whole_func_call(op))
            }
            Self::Rle8Blit => match address {
                // `0x60649d` (bottom-up BMPs) merges `0x6064b8` as straight-line fallthrough and
                // branches directly to `0x6064c2` (unclipped) or `0x606649` (clipped), so hook all 3.
                0x6064b8 | 0x6064c2 | 0x606649 => {
                    Some(emit_block_jump_call(8, *context.id.get(&0x6068ff)?))
                }
                _ => None,
            },
            Self::BitmapFont => match address {
                0x60aad3 => Some(emit_block_jump_call(9, *context.id.get(&0x60ab6c)?)),
                _ => None,
            },
            Self::StringHash => match address {
                0x5b8dba => Some(hash::emit_whole_native()),
                _ => None,
            },
            Self::Ftol => match address {
                0x63604c => Some(fast_leaf::emit_ftol_native()),
                _ => None,
            },
            Self::BucketScan => match address {
                0x580a92 => Some(fast_leaf::emit_bucket_scan_native()),
                _ => None,
            },
            Self::Mp3DecodeFrame => match address {
                0x62f56b => Some(emit_whole_func_call(10)),
                _ => None,
            },
            Self::Mp3Deinterleave => match address {
                0x5f7cc6 => Some(emit_block_jump_call(11, *context.id.get(&0x5f7d20)?)),
                _ => None,
            },
            Self::IsoFloorSpan => match address {
                0x49db98 => Some(emit_whole_func_call(12)),
                _ => None,
            },
            Self::HashIterNext => match address {
                0x58757c => Some(emit_whole_func_call(13)),
                _ => None,
            },
            Self::IsoWallCols => match address {
                0x49da72 => Some(fast_leaf::emit_iso_wall_cols_with_early_out(nk_import)),
                _ => None,
            },
            Self::IsoMaskedSpan => match address {
                0x49ee29 => Some(emit_whole_func_call(42)),
                0x49ef5f => Some(emit_block_jump_call(15, *context.id.get(&0x49efb3)?)),
                _ => None,
            },
            Self::IsoPalSpanUnclipped => match address {
                0x49f832 => Some(fast_leaf::emit_iso_pal_span_unclipped(
                    *context.id.get(&0x49f855)?,
                    depth,
                )),
                _ => None,
            },
            Self::IsoPalSpanClipped => match address {
                0x49fbdb => Some(fast_leaf::emit_iso_pal_span_clipped(
                    *context.id.get(&0x49fbfb)?,
                    depth,
                )),
                _ => None,
            },
            Self::CacheGcSweep => match address {
                0x5a0457 => Some(emit_block_jump_call(16, *context.id.get(&0x5a0479)?)),
                _ => None,
            },
            Self::IsoSpriteZBlit => match address {
                0x4bbf78 => Some(emit_whole_func_call(17)),
                _ => None,
            },
            Self::Mp3Reinterleave => match address {
                0x5f8ff7 => Some(emit_block_jump_call(18, *context.id.get(&0x5f904e)?)),
                _ => None,
            },
            Self::PacodeMat3x3 => match address {
                0x665540 => Some(emit_block_jump_call(19, *context.id.get(&0x6655a9)?)),
                _ => None,
            },
            Self::Spr2PalSpan => match address {
                0x4ba845 => Some(fast_leaf::emit_spr2_pal_span(
                    *context.id.get(&0x4ba862)?,
                    depth,
                )),
                _ => None,
            },
            Self::VecScanU32 => match address {
                0x5da3c9 => Some(fast_leaf::emit_vec_scan_u32(
                    *context.id.get(&0x5da3d6)?,
                    depth,
                )),
                _ => None,
            },
            Self::RotTileQuad => match address {
                0x4796d9 => Some(fast_leaf::emit_rot_tile_quad_native()),
                _ => None,
            },
            Self::RotTileByte => match address {
                0x48d490 => Some(fast_leaf::emit_rot_tile_byte_native()),
                _ => None,
            },
            Self::HashClearSkipNull => match address {
                0x5824c8 => Some(fast_leaf::emit_hash_clear_skip_null(
                    *context.id.get(&0x5824d2)?,
                    *context.id.get(&0x5824f9)?,
                    depth,
                )),
                _ => None,
            },
            Self::Stride68Scan => match address {
                0x4e988f => Some(fast_leaf::emit_stride68_scan_native()),
                _ => None,
            },
            Self::BinSearch40 => match address {
                0x49da22 => Some(fast_leaf::emit_bin_search_40_native()),
                _ => None,
            },
            Self::IsoZMaskSpan => match address {
                0x4c4aee => Some(emit_whole_func_call(41)),
                0x4c4bbf => Some(emit_block_jump_call(20, *context.id.get(&0x4c4bf6)?)),
                _ => None,
            },
            Self::IsoShadowSpan => match address {
                // Hook pre-loop setup block `0x4b14c7` (once per row, after `jle 0x4b1555`) with
                // a 0-FFI inline `HOST_FLAGS_ADDR + 0` (`pan_lod_active`) pre-check before calling `op=21`.
                0x4b14c7 => Some(fast_leaf::emit_iso_shadow_span_with_lod_precheck(
                    *context.id.get(&0x4b1555)?,
                    depth,
                    nk_import,
                )),
                _ => None,
            },
            Self::EaXaDecodeMono => match address {
                0x5fbf78 => Some(emit_block_jump_call(22, *context.id.get(&0x5fbf8e)?)),
                _ => None,
            },
            Self::EaXaStepMono => match address {
                0x5fc013 => Some(emit_whole_func_call(23)),
                _ => None,
            },
            Self::VertexAabb => match address {
                0x5c74c0 => Some(emit_whole_func_call(24)),
                _ => None,
            },
            Self::IsoUvSpan => match address {
                0x49d957 => Some(fast_leaf::emit_iso_uv_span_native(
                    *context.id.get(&0x49d9e7)?,
                    depth,
                )),
                _ => None,
            },
            Self::Entry32VecFind => match address {
                0x5c10f4 => Some(emit_block_jump_call(26, *context.id.get(&0x5c110a)?)),
                _ => None,
            },
            Self::TrieStringMatch => match address {
                // `0x472945` (`xor edi, edi`, the 99.9999% post-init hot path) falls straight through
                // to `0x472947`, so `build_segments()` inlines `0x472947` into `0x472945`. Hook both!
                0x472945 | 0x472947 => Some(emit_block_jump_call(27, *context.id.get(&0x472aa3)?)),
                _ => None,
            },
            Self::HashIterNext2 => match address {
                0x41ddb4 => Some(fast_leaf::emit_hash_iter_next2_native()),
                _ => None,
            },
            Self::IsoBoundsSearch => match address {
                0x4ad76a => Some(fast_leaf::emit_iso_bounds_top_cull(
                    *context.id.get(&0x4ad798)?,
                    depth,
                )),
                0x4ad80f => Some(fast_leaf::emit_iso_bounds_search(
                    *context.id.get(&0x4ad851)?,
                    depth,
                )),
                _ => None,
            },
            Self::CrtFloor => match address {
                0x6369f9 => Some(fast_leaf::emit_crt_floor_native()),
                _ => None,
            },
            Self::IsoTileLightAvg => match address {
                0x49ceba => Some(fast_leaf::emit_iso_tile_light_avg_native()),
                _ => None,
            },
            Self::IsoTileFlagCheck => match address {
                0x47c29a => Some(fast_leaf::emit_iso_tile_flag_check_native()),
                _ => None,
            },
            Self::Spr2RowSkip => match address {
                0x4ba71b => Some(fast_leaf::emit_spr2_row_skip_native()),
                _ => None,
            },
            Self::HashFind32 => match address {
                0x575b11 => Some(fast_leaf::emit_hash_find32_native()),
                _ => None,
            },
            Self::PtrArrayFind18 => match address {
                0x41f12e => Some(fast_leaf::emit_ptr_array_find18_native()),
                _ => None,
            },
            Self::VecContainsU32 => match address {
                0x410285 => Some(fast_leaf::emit_vec_contains_u32_native()),
                _ => None,
            },
            Self::IsoSpriteZBlitWhole => match address {
                0x4bbca9 => Some(emit_whole_func_call(28)),
                0x4bc7f7 => Some(emit_whole_func_call(29)),
                _ => None,
            },
            Self::Pass0DrawSkip => match address {
                // Skip the redundant Pass 0 tile/roof traversal (`0x4ad3ba..0x4ad595`)
                // when `DrawContext.flags[0]` has neither color nor Z enabled (`(flags & 7) == 0`),
                // jumping straight to post-loop unlock `0x4ad59c`.
                0x4ad3ba => Some(emit_block_jump_call(30, *context.id.get(&0x4ad59c)?)),
                _ => None,
            },
            Self::HouseViewerSmoothPan => match address {
                // Hook `HouseViewer::Draw` right at `0x4a8d7c` (when arrow-key smooth scroll
                // is idle) to track live Lot camera telemetry and feed clamped 4-px-aligned
                // direct-deltas directly into `0x4a8d72` (`push eax; mov ecx, esi; call 0x4a83dc`).
                0x4a8d7c => Some(emit_block_jump_call(31, *context.id.get(&0x4a8d72)?)),
                // Hook `0x4a90e7` right after 2D + 3D World draws finish and right before
                // `Unlock` (`0x4a90f0`) to capture the clean World framebuffer before HUD composition.
                0x4a90e7 => Some(emit_observer_call(46)),
                _ => None,
            },
            Self::Spr2DecodeRow => match address {
                0x4ba5c5 => Some(emit_whole_func_call(32)),
                _ => None,
            },
            Self::IsoWallFlagsRot => match address {
                0x4aef32 => Some(fast_leaf::emit_iso_wall_flags_rot_native()),
                _ => None,
            },
            Self::IsoProjectScreenYZ => match address {
                0x4c9e4d => Some(emit_whole_func_call(34)),
                _ => None,
            },
            Self::IsoTileToScreen => match address {
                0x4a9e60 => Some(fast_leaf::emit_iso_tile_to_screen_native()),
                _ => None,
            },
            Self::IsoSubtileToScreen => match address {
                0x4a9fd7 => Some(emit_whole_func_call(36)),
                _ => None,
            },
            Self::Aabb8CornerProject => match address {
                // Segment starts right after `call 0x59a42e` (`0x59a2f5`) and jumps to
                // `0x59a3a4` (right after `call 0x5c74c0`), fusing 8-corner expansion +
                // PACODE 3x3 matrix/translation transform + AABB reduction into 1 native call.
                0x59a2f5 => Some(emit_block_jump_call(37, *context.id.get(&0x59a3a4)?)),
                _ => None,
            },
            Self::IsoProjectToDrawCtx => match address {
                0x4b99c2 => Some(emit_whole_func_call(38)),
                _ => None,
            },
            Self::IsoPosSetupAndProject => match address {
                0x4b97eb => Some(fast_leaf::emit_iso_pos_setup_and_project_native()),
                _ => None,
            },
            Self::IsoFloorLightLookup => match address {
                0x46755a => Some(fast_leaf::emit_iso_floor_light_lookup_native()),
                _ => None,
            },
            Self::IsoFloorTileSkip => match address {
                0x4adba1 => Some(fast_leaf::emit_iso_floor_tile_skip(
                    *context.id.get(&0x4aedfc)?,
                    depth,
                )),
                _ => None,
            },
            Self::IsoFloorTileUnclipped => match address {
                0x49d3f7 => Some(emit_whole_func_call(43)),
                _ => None,
            },
            Self::IsoFloorTileClipped => match address {
                0x49dc44 => Some(emit_whole_func_call(44)),
                _ => None,
            },
            Self::AlphaBlendLutInit => match address {
                0x49a47f => Some(emit_block_jump_call(45, *context.id.get(&0x49a58b)?)),
                _ => None,
            },
            Self::GraphicSystemUpdateScreen => match address {
                // Hook `0x5c8eb0` right after all dirty-rect blits finish inside
                // `GraphicSystem::UpdateScreen` (`0x5c8e5f`) for atomic World + Primary publish.
                0x5c8eb0 => Some(emit_observer_call(47)),
                _ => None,
            },
            _ => None,
        }
    }
}

pub(super) fn recognize(image: &GuestMem, base: u32, address: u32) -> Option<Kernel> {
    let (length, fingerprint, kernel) = match address {
        0x499b54 => (1137, 0x5f0a95f0fb3cf705u64, Kernel::Compositor565),
        0x498830 => (1147, 0xe5767f4600a52773u64, Kernel::Compositor565),
        0x5b8dba => (57, 0x4a457b254a26e704u64, Kernel::StringHash),
        0x434ffd => (53, 0x0c9e770f3074dc7bu64, Kernel::Geometry),
        0x469792 => (75, 0x4cabf73935d25dbcu64, Kernel::RectScan),
        0x4697dd => (149, 0x8954b7d34140eb51u64, Kernel::RectScan),
        0x606395 => (1409, 0x1c99698941b50ffbu64, Kernel::Rle8Blit),
        0x60a98a => (632, 0x5e7331d82e6a9d83u64, Kernel::BitmapFont),
        0x63604c => (39, 0xab94bdad58fb995au64, Kernel::Ftol),
        0x580a92 => (68, 0x6417e596b466c214u64, Kernel::BucketScan),
        0x62f56b => (970, 0x01d46282129c3e24u64, Kernel::Mp3DecodeFrame),
        0x5f7b85 => (463, 0x66e428173f3ce06fu64, Kernel::Mp3Deinterleave),
        0x49db98 => (172, 0x6dcf1d81b8273e50u64, Kernel::IsoFloorSpan),
        0x58757c => (63, 0x81e6648af4ff1c5au64, Kernel::HashIterNext),
        0x49da72 => (294, 0x531ab3504d38a6d5u64, Kernel::IsoWallCols),
        0x49ee29 => (492, 0x5fd72761885292e1u64, Kernel::IsoMaskedSpan),
        0x49f7a1 => (324, 0x5df69f3ecbe0603cu64, Kernel::IsoPalSpanUnclipped),
        0x49fac2 => (517, 0xd7ede95187563d22u64, Kernel::IsoPalSpanClipped),
        0x5a042b => (83, 0xacc03501ef451223u64, Kernel::CacheGcSweep),
        0x4bbf78 => (761, 0xd24d7c7963b1def4u64, Kernel::IsoSpriteZBlit),
        0x5f8eaa => (541, 0x03447870755bb2e5u64, Kernel::Mp3Reinterleave),
        0x665290 => (72, 0x54e6a63f895014f1u64, Kernel::PacodeMat3x3),
        0x6652d8 => (90, 0x048686ff1dd1d1f2u64, Kernel::PacodeMat3x3),
        0x4ba7cf => (309, 0x4257922ba18d91b2u64, Kernel::Spr2PalSpan),
        0x5da398 => (81, 0x6af707f735bf7432u64, Kernel::VecScanU32),
        0x4796d9 => (94, 0x6afc44d5a5287916u64, Kernel::RotTileQuad),
        0x48d490 => (50, 0x905fe4757ee8f189u64, Kernel::RotTileByte),
        0x5824b6 => (75, 0x0b25a9d0f243adbeu64, Kernel::HashClearSkipNull),
        0x4e988f => (49, 0x4b8da687dcb505bdu64, Kernel::Stride68Scan),
        0x49da22 => (80, 0x2e86530a35cca7f3u64, Kernel::BinSearch40),
        0x4c4aee => (368, 0x8d3b2530f3fbb6d7u64, Kernel::IsoZMaskSpan),
        0x4b12d3 => (679, 0x13c7b97f1db60516u64, Kernel::IsoShadowSpan),
        0x5fbf2e => (229, 0xfdf935ee8a10282eu64, Kernel::EaXaDecodeMono),
        0x5fc013 => (341, 0x64626783d24cfb4fu64, Kernel::EaXaStepMono),
        0x5c74c0 => (384, 0x5700db91eb7a3f55u64, Kernel::VertexAabb),
        0x49d914 => (234, 0x428258fbf4692570u64, Kernel::IsoUvSpan),
        0x5c10b4 => (177, 0x3d5c625da2e479e4u64, Kernel::Entry32VecFind),
        0x4728e9 => (554, 0x1efc59e0f4ce0eafu64, Kernel::TrieStringMatch),
        0x41ddb4 => (69, 0x6e281a2f4332cb5au64, Kernel::HashIterNext2),
        0x4ad6cc => (1007, 0x91dd01470a61e37au64, Kernel::IsoBoundsSearch),
        0x6369f9 => (207, 0x1fa6037992eeb973u64, Kernel::CrtFloor),
        0x49ceba => (198, 0xb946b5fd5b99048au64, Kernel::IsoTileLightAvg),
        0x47c29a => (69, 0x7ac983128791bfa4u64, Kernel::IsoTileFlagCheck),
        0x4ba71b => (180, 0x373b4516f3843795u64, Kernel::Spr2RowSkip),
        0x575b11 => (56, 0x31f9b4c0ad0fd04bu64, Kernel::HashFind32),
        0x41f12e => (44, 0x4ad85f2ddc26fc7cu64, Kernel::PtrArrayFind18),
        0x410285 => (38, 0xa2ee7b8966e3c176u64, Kernel::VecContainsU32),
        0x4bbca9 => (719, 0x686c0c243a24ede8u64, Kernel::IsoSpriteZBlitWhole),
        0x4bc7f7 => (1056, 0x629cd60d6a98d774u64, Kernel::IsoSpriteZBlitWhole),
        0x4ad0c7 => (1492, 0x68c3f5e8eddad9aeu64, Kernel::Pass0DrawSkip),
        0x4a8b45 => (2336, 0x326022d29d03d24du64, Kernel::HouseViewerSmoothPan),
        0x4ba5c5 => (342, 0x767bc13b1378d87fu64, Kernel::Spr2DecodeRow),
        0x4aef32 => (159, 0x862f34e041847eb5u64, Kernel::IsoWallFlagsRot),
        0x4c9e4d => (333, 0xcac81e1682bc5b42u64, Kernel::IsoProjectScreenYZ),
        0x4a9e60 => (375, 0x02149804731240cau64, Kernel::IsoTileToScreen),
        0x4a9fd7 => (482, 0xce0cb91c785694afu64, Kernel::IsoSubtileToScreen),
        0x59a1ce => (608, 0xb81ea063f8bd511au64, Kernel::Aabb8CornerProject),
        0x4b99c2 => (423, 0x28e814bd858bab7fu64, Kernel::IsoProjectToDrawCtx),
        0x4b97eb => (88, 0x85433a65eb47df71u64, Kernel::IsoPosSetupAndProject),
        0x46755a => (526, 0xdf9626d6e74c200au64, Kernel::IsoFloorLightLookup),
        0x4adabb => (5000, 0xac54a8f6923c115au64, Kernel::IsoFloorTileSkip),
        0x49d3f7 => (1309, 0xbf0c5b19a3995715u64, Kernel::IsoFloorTileUnclipped),
        0x49dc44 => (1197, 0x0b9d49a19deacd4bu64, Kernel::IsoFloorTileClipped),
        0x49a42a => (355, 0x97b3b3cb76bc1f61u64, Kernel::AlphaBlendLutInit),
        0x5c8e5f => (88, 0x5878368ebb39e817u64, Kernel::GraphicSystemUpdateScreen),
        _ => return None,
    };
    let offset = address.checked_sub(base)? as usize;
    let mut hash = 0xcbf29ce484222325u64;
    for i in 0..length {
        hash = (hash ^ u64::from(image.get(offset + i)?)).wrapping_mul(0x100000001b3);
    }
    (hash == fingerprint).then_some(kernel)
}

fn binary(mut left: Seq, right: Seq, op: u8) -> Seq {
    left.extend(right);
    left.push(op);
    left
}
fn load(address: Seq, op: u8, alignment: u8) -> Seq {
    let mut code = address;
    code.extend([op, alignment, 0]);
    code
}
fn store(address: Seq, value: Seq) -> Seq {
    let mut code = address;
    code.extend(value);
    code.extend([Op::I32_STORE, 2, 0]);
    code
}
fn memory_bytes() -> Seq {
    let mut code = vec![0x3f, 0, Op::I64_EXTEND_I32_U];
    code.extend(i64c(16));
    code.push(Op::I64_SHL);
    code
}
fn within_length(address: Seq, length: Seq) -> Seq {
    let mut code = address;
    code.push(Op::I64_EXTEND_I32_U);
    code.extend(length);
    code.push(Op::I64_ADD);
    code.extend(memory_bytes());
    code.push(0x58); // i64.le_u
    code
}

fn extend(value: Seq) -> Seq {
    let mut code = value;
    code.push(Op::I64_EXTEND_I32_U);
    code
}
fn disjoint(left: Seq, left_length: Seq, right: Seq, right_length: Seq) -> Seq {
    let before = binary(
        binary(extend(left.clone()), extend(left_length), Op::I64_ADD),
        extend(right.clone()),
        0x58,
    );
    let after = binary(
        binary(extend(right), extend(right_length), Op::I64_ADD),
        extend(left),
        0x58,
    );
    binary(before, after, Op::I32_OR)
}

/// Batch only a validated span up to the next original REP checkpoint. A span
/// containing a fault uses the scalar translation, retaining partial progress.
pub(super) fn repeated_store(size: u8) -> Seq {
    let mut code = vec![Op::BLOCK, 0x40];
    let guard = |code: &mut Seq, condition: Seq| {
        code.extend(condition);
        code.extend([Op::I32_EQZ, Op::BR_IF, 0]);
    };
    code.extend(binary(
        reg(abi::ECX),
        i32c(super::scheduling::REP_INTERVAL - 1),
        Op::I32_AND,
    ));
    code.extend(local_set(T1));
    // A zero remainder starts a full 1024-iteration checkpoint interval.
    code.extend(local_get(T1));
    code.extend(i32c(super::scheduling::REP_INTERVAL));
    code.extend(local_get(T1));
    code.extend([Op::SELECT]);
    code.extend(local_set(T1));
    guard(&mut code, binary(local_get(T1), i32c(8), Op::I32_GE_U));
    let backwards = binary(reg(abi::FLAGS), i32c(abi::DF), Op::I32_AND);
    let start = extend(reg(abi::EDI));
    let previous = binary(
        extend(binary(local_get(T1), i32c(1), Op::I32_SUB)),
        i64c(i64::from(size)),
        Op::I64_MUL,
    );
    let low = binary(start.clone(), previous, 0x7d); // i64.sub
    code.extend(low.clone());
    code.extend(start.clone());
    code.extend(backwards.clone());
    code.push(Op::SELECT);
    code.extend(i64c(0));
    code.push(0x59); // i64.ge_s
    guard(&mut code, Vec::new());
    let high_backwards = binary(start.clone(), i64c(i64::from(size)), Op::I64_ADD);
    let high_forwards = binary(
        start,
        binary(extend(local_get(T1)), i64c(i64::from(size)), Op::I64_MUL),
        Op::I64_ADD,
    );
    code.extend(high_backwards);
    code.extend(high_forwards);
    code.extend(backwards.clone());
    code.push(Op::SELECT);
    code.extend(memory_bytes());
    code.push(0x58);
    guard(&mut code, Vec::new());
    code.extend(i32c(-i32::from(size)));
    code.extend(i32c(i32::from(size)));
    code.extend(backwards);
    code.push(Op::SELECT);
    code.extend(local_set(B));
    code.extend(reg(abi::EAX));
    code.extend(local_set(A));
    code.extend(reg(abi::EDI));
    code.extend(local_set(T2));
    code.extend(local_get(T1));
    code.extend(local_set(T3));
    code.extend([Op::LOOP, 0x40]);
    code.extend(local_get(T2));
    code.extend(local_get(A));
    code.extend(match size {
        1 => [Op::I32_STORE8, 0, 0],
        2 => [Op::I32_STORE16, 1, 0],
        _ => [Op::I32_STORE, 2, 0],
    });
    code.extend(binary(local_get(T2), local_get(B), Op::I32_ADD));
    code.extend(local_set(T2));
    code.extend(binary(local_get(T3), i32c(-1), Op::I32_ADD));
    code.extend(local_set(T3));
    code.extend(local_get(T3));
    code.extend([Op::BR_IF, 0, Op::END]);
    code.extend(set_reg(abi::EDI, local_get(T2)));
    code.extend(set_reg(
        abi::ECX,
        binary(reg(abi::ECX), local_get(T1), Op::I32_SUB),
    ));
    code.extend([Op::BR, 1, Op::END]); // continue the original REP loop
    code
}

#[cfg(test)]
#[path = "../../tests/unit/translate/kernels.rs"]
mod tests;
