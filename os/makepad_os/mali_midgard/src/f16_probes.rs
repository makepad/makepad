//! Mandatory Mali-T860 r2p0 (Midgard v5) native `f16` silicon micro-probe builders.
//!
//! Each probe renders a 64×64 quad into linear `BGRA8888`, reads back the center pixel
//! `[B, G, R, A]`, and validates `|obs - exp| <= 1` with zero `JS_STATUS` faults:
//! - `T_F16_ALU_A` / `T_F16_ALU_B`: 8×`f16` `r26` inline constants, `Bits16` `Fadd`,
//!   1-cycle `Bits16` FMA (`VMUL -> r24 -> VADD`), `rep_low`/`rep_high`, `OutMod::Clamp0_1`,
//!   single-lane 16-bit write masks (`0x02`/`0x20`), `abs`/`neg`, 16-bit bitwise `Select`
//!   driven by a 32-bit `Flt` mask, and `AluBundle::writeout_from_f16`.
//! - `T_F16_MIXED_LO` / `T_F16_MIXED_HI`: `DestOverride::Lower`/`Upper` full-half & single-lane
//!   narrowing (`0x0C` / `0x30`) against sentinel neighbors plus mixed `Bits32` widening (`half=1`).
//! - `T_F16_VARY_FMT`: `ST_VARY_32`/`LD_VARY_32` over `MaliFormat::Rgba16F` (`Perspective`) and
//!   `MaliFormat::Rg16F` (`Flat`), isolating Midgard `v5.xml` 16F format IDs.
//! - `T_F16_VARY_16`: `ST_VARY_16 (0xD5)` + `LD_VARY_16 (0x99)` targeting both `r1.lo` (`mask4=0x3`)
//!   and `r1.hi` (`mask4=0xC`) with non-clobber verification.
//! - `T_F16_VARY_16_MASKF`: the same with `ST_VARY_16` slot 1 stored under `mask4=0xF` instead of
//!   `0x3`. If `mask4` counts 32-bit words, `0x3` already covers the four halves and `0xF` spills
//!   into the record's padding (the stride is 16 B here, so it stays inside its own vertex); if it
//!   counts 16-bit halves, only `0xF` writes all four. Both probes expect the same pixel, so their
//!   PASS/FAIL pair says which reading the silicon uses.

use makepad_os_mali::desc::{swizzle, MaliFormat};

use crate::isa::*;

/// Encoded shader stage binary for a silicon micro-probe.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct F16ProbeStage {
    pub first_tag: BundleTag,
    pub work_reg_count: u8,
    pub code_bytes: Vec<u8>,
}

/// Varying descriptor metadata matching `AttributeMeta::new(1, format, swizzle, byte_offset)`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct F16ProbeVaryingDesc {
    pub slot: u16,
    pub format: MaliFormat,
    pub swizzle: u16,
    pub byte_offset: u32,
}

/// Complete self-contained Midgard v5 `f16` silicon micro-probe specification.
#[derive(Clone, Debug, PartialEq)]
pub struct F16ProbeSpec {
    pub name: &'static str,
    pub vertex: F16ProbeStage,
    pub fragment: F16ProbeStage,
    pub varying_meta: Vec<F16ProbeVaryingDesc>,
    pub varying_stride: u32,
    /// Reference vertex attribute 1 RGBA at the quad center (`u=0.5, v=0.5`).
    pub center_attr1: [f32; 4],
    /// Expected linear RGBA float color `[R, G, B, A]` at quad center.
    pub expected_rgba: [f32; 4],
    /// Expected linear `BGRA8888` unorm pixel `[B, G, R, A]` at quad center (`|obs - exp| <= 1`).
    pub expected_bgra8: [u8; 4],
}

/// Pack 8 IEEE-754 `f32` values into 8 little-endian `f16` lanes inside a 128-bit `[u32; 4]` quadword.
pub fn pack_f16x8(vals: [f32; 8]) -> [u32; 4] {
    let mut out = [0u32; 4];
    for i in 0..4 {
        let lo = u32::from(f32_to_f16(vals[2 * i]));
        let hi = u32::from(f32_to_f16(vals[2 * i + 1]));
        out[i] = lo | (hi << 16);
    }
    out
}

/// Quantize linear float RGBA `[R, G, B, A]` to `BGRA8888` unorm bytes `[B, G, R, A]`.
pub fn rgba_to_bgra8(rgba: [f32; 4]) -> [u8; 4] {
    let q = |v: f32| -> u8 { (v.clamp(0.0, 1.0) * 255.0 + 0.5) as u8 };
    [q(rgba[2]), q(rgba[1]), q(rgba[0]), q(rgba[3])]
}

/// Verify each BGRA channel matches within 1 LSB (`|obs - exp| <= 1`).
pub fn check_bgra8_within_1_lsb(observed: [u8; 4], expected: [u8; 4]) -> bool {
    (0..4).all(|i| observed[i].abs_diff(expected[i]) <= 1)
}

/// Chain lookahead `next_tag` across `bundles`, terminate with `EndOfShader`, and self-validate.
pub fn encode_bundles(bundles: &[Bundle]) -> (BundleTag, Vec<u8>) {
    assert!(!bundles.is_empty(), "probe bundle stream must be non-empty");
    let first_tag = bundles[0].tag();
    let mut code = Vec::with_capacity(bundles.len() * 16);
    for i in 0..bundles.len() {
        let next = if i + 1 < bundles.len() {
            bundles[i + 1].tag()
        } else {
            BundleTag::EndOfShader
        };
        code.extend_from_slice(&bundles[i].encode(next));
    }
    decode_stream(first_tag, &code).expect("probe stream must decode cleanly");
    (first_tag, code)
}

fn alu32(
    unit: AluUnit,
    op: AluOp,
    dst: u8,
    src1: u8,
    src2: u8,
    mask: WriteMask,
    swizzle1: Swizzle,
    swizzle2: Swizzle,
) -> VectorAlu {
    VectorAlu {
        unit,
        op,
        reg_mode: RegMode::Bits32,
        dest_override: DestOverride::None,
        dst,
        src1,
        src2,
        has_inline_const: src1 == reg::INLINE_CONST || src2 == reg::INLINE_CONST,
        mask,
        swizzle1,
        swizzle2,
        mod1: SrcMod::NONE,
        mod2: SrcMod::NONE,
        outmod: OutMod::None,
    }
}

fn alu16(
    unit: AluUnit,
    op: AluOp,
    dst: u8,
    src1: u8,
    src2: u8,
    mask: u8,
    swizzle1: Swizzle,
    swizzle2: Swizzle,
    mod1: SrcMod,
    mod2: SrcMod,
    outmod: OutMod,
) -> VectorAlu {
    VectorAlu {
        unit,
        op,
        reg_mode: RegMode::Bits16,
        dest_override: DestOverride::None,
        dst,
        src1,
        src2,
        has_inline_const: src1 == reg::INLINE_CONST || src2 == reg::INLINE_CONST,
        mask: WriteMask(mask),
        swizzle1,
        swizzle2,
        mod1,
        mod2,
        outmod,
    }
}

/// Minimal passthrough VS: `LD_ATTR_32 r0, attr 0` -> `r27` -> `ST_VARY_32 slot 0 (gl_Position)`.
pub fn passthrough_pos_vs() -> F16ProbeStage {
    let bundles = [
        Bundle::Ldst(LdstBundle::single(LdstWord::ld_attr(0, 0, 0xF))),
        Bundle::Alu(AluBundle::single(
            alu32(AluUnit::Vmul, AluOp::Fmov, reg::LDST_DATA, reg::UNUSED, 0, WriteMask::XYZW, Swizzle::XYZW, Swizzle::XYZW),
            None,
        )),
        Bundle::Ldst(LdstBundle::single(LdstWord::st_vary(reg::LDST_DATA, 0, 0xF))),
    ];
    let (first_tag, code_bytes) = encode_bundles(&bundles);
    F16ProbeStage { first_tag, work_reg_count: 1, code_bytes }
}

/// `T_F16_ALU_A`: 8×`f16` `r26` inline constant load (`0xFF`) -> `Bits16` `Fadd` with `rep_high=1`
/// (`0x0F`) -> 1-cycle `Bits16` FMA (`VMUL -> r24 -> VADD`, `rep_low=1`, `0xF0`, `Clamp0_1`) ->
/// `writeout_from_f16(r2, true, BGRA)`.
pub fn probe_t_f16_alu_fma() -> F16ProbeSpec {
    // r1.lo = [0.125, 0.25, 0.5, 0.25], r1.hi = [0.125, 0.25, 0.25, 0.75]
    let c_r1 = pack_f16x8([0.125, 0.25, 0.5, 0.25, 0.125, 0.25, 0.25, 0.75]);
    // r2.lo = r1.lo + r1.hi = [0.25, 0.5, 0.75, 1.0]
    let rep_hi = SrcMod { rep_high: true, ..SrcMod::NONE };
    let rep_lo = SrcMod { rep_low: true, ..SrcMod::NONE };
    // FMA into r2.hi: clamp01(r2.lo * r1.hi + [0.25, 0.5, 0.625, 0.5])
    //   = clamp01([0.03125 + 0.25, 0.125 + 0.5, 0.1875 + 0.625, 0.75 + 0.5])
    //   = [0.28125, 0.625, 0.8125, 1.0]
    let c_bias = pack_f16x8([0.25, 0.5, 0.625, 0.5, 0.0, 0.0, 0.0, 0.0]);
    let fma_vmul = alu16(
        AluUnit::Vmul,
        AluOp::Fmul,
        reg::PIPE_VMUL,
        2,
        1,
        0xF0,
        Swizzle::XYZW,
        Swizzle::XYZW,
        rep_lo,
        SrcMod::NONE,
        OutMod::None,
    );
    let fma_vadd = alu16(
        AluUnit::Vadd,
        AluOp::Fadd,
        2,
        reg::PIPE_VMUL,
        reg::INLINE_CONST,
        0xF0,
        Swizzle::XYZW,
        Swizzle::XYZW,
        SrcMod::NONE,
        rep_lo,
        OutMod::Clamp0_1,
    );
    let fma_bundle = AluBundle {
        vmul: Some(fma_vmul),
        vadd: Some(fma_vadd),
        vlut: None,
        branch: None,
        inline_const: Some(c_bias),
    };

    let fs_bundles = [
        Bundle::Alu(AluBundle::single(
            alu16(
                AluUnit::Vmul,
                AluOp::Fmov,
                1,
                reg::UNUSED,
                reg::INLINE_CONST,
                0xFF,
                Swizzle::XYZW,
                Swizzle::XYZW,
                SrcMod::NONE,
                SrcMod::NONE,
                OutMod::None,
            ),
            Some(c_r1),
        )),
        Bundle::Alu(AluBundle::single(
            alu16(
                AluUnit::Vadd,
                AluOp::Fadd,
                2,
                1,
                1,
                0x0F,
                Swizzle::XYZW,
                Swizzle::XYZW,
                SrcMod::NONE,
                rep_hi,
                OutMod::None,
            ),
            None,
        )),
        Bundle::Alu(fma_bundle),
        Bundle::Alu(AluBundle::writeout_from_f16(2, true, Swizzle::BGRA)),
    ];
    let (first_tag, code_bytes) = encode_bundles(&fs_bundles);
    let expected_rgba = [0.28125, 0.625, 0.8125, 1.0];
    F16ProbeSpec {
        name: "T_F16_ALU_A",
        vertex: passthrough_pos_vs(),
        fragment: F16ProbeStage { first_tag, work_reg_count: 3, code_bytes },
        varying_meta: Vec::new(),
        varying_stride: 0,
        center_attr1: [0.0; 4],
        expected_rgba,
        expected_bgra8: rgba_to_bgra8(expected_rgba),
    }
}

/// `T_F16_ALU_B`: single-lane `f16` write masks (`0x02` & `0x20`), `abs`/`neg` modifiers in
/// `Bits16`, and 16-bit bitwise `Select` (`Inot`/`Iand`/`Ior`) driven by a 32-bit `Flt` mask,
/// proving all 6 untouched half-lanes retain sentinel values.
pub fn probe_t_f16_alu_mask_select() -> F16ProbeSpec {
    // Sentinels in r1: lo=[0.25, 0.125, 0.75, 1.0], hi=[0.125, 0.125, 0.375, 0.875]
    let c_r1 = pack_f16x8([0.25, 0.125, 0.75, 1.0, 0.125, 0.125, 0.375, 0.875]);
    // Signed inputs in r2: h1 = -0.5, h5 = -0.625
    let c_r2 = pack_f16x8([0.0, -0.5, 0.0, 0.0, 0.0, -0.625, 0.0, 0.0]);
    // 32-bit compare operands for Flt -> r3.x = 0xFFFF_FFFF (true), r3.y = 0x0000_0000 (false).
    let c_cmp_a = [0.25f32.to_bits(), 0.75f32.to_bits(), 0, 0];
    let c_cmp_b = [0.75f32.to_bits(), 0.25f32.to_bits(), 0, 0];
    let rep_hi = SrcMod { rep_high: true, ..SrcMod::NONE };
    let mask_swiz = Swizzle::lanes(0, 0, 2, 2); // reads r3.h0 (0xFFFF) for lanes 0,1 and r3.h2 (0x0000) for lanes 2,3

    let fs_bundles = [
        // 0: load r1 sentinels
        Bundle::Alu(AluBundle::single(
            alu16(AluUnit::Vmul, AluOp::Fmov, 1, reg::UNUSED, reg::INLINE_CONST, 0xFF, Swizzle::XYZW, Swizzle::XYZW, SrcMod::NONE, SrcMod::NONE, OutMod::None),
            Some(c_r1),
        )),
        // 1: load r2 signed sources
        Bundle::Alu(AluBundle::single(
            alu16(AluUnit::Vmul, AluOp::Fmov, 2, reg::UNUSED, reg::INLINE_CONST, 0xFF, Swizzle::XYZW, Swizzle::XYZW, SrcMod::NONE, SrcMod::NONE, OutMod::None),
            Some(c_r2),
        )),
        // 2: single-lane mask=0x02: r1.h1 = abs(r2.h1) = 0.5
        Bundle::Alu(AluBundle::single(
            alu16(AluUnit::Vmul, AluOp::Fmov, 1, reg::UNUSED, 2, 0x02, Swizzle::XYZW, Swizzle::YYYY, SrcMod::NONE, SrcMod::ABS, OutMod::None),
            None,
        )),
        // 3: single-lane mask=0x20: r1.h5 = -r2.h5 = 0.625
        Bundle::Alu(AluBundle::single(
            alu16(AluUnit::Vmul, AluOp::Fmov, 1, reg::UNUSED, 2, 0x20, Swizzle::XYZW, Swizzle::YYYY, SrcMod::NONE, SrcMod::NEG, OutMod::None),
            None,
        )),
        // 4: load r3.xy = [0.25, 0.75] (f32)
        Bundle::Alu(AluBundle::single(
            alu32(AluUnit::Vmul, AluOp::Fmov, 3, reg::UNUSED, reg::INLINE_CONST, WriteMask::XY, Swizzle::XYZW, Swizzle::XYZW),
            Some(c_cmp_a),
        )),
        // 5: r3.xy = Flt(r3.xy, [0.75, 0.25]) -> [0xFFFF_FFFF, 0x0000_0000]
        //    As 16-bit half-lanes in r3.lo: [0xFFFF, 0xFFFF, 0x0000, 0x0000].
        Bundle::Alu(AluBundle::single(
            alu32(AluUnit::Vadd, AluOp::Flt, 3, 3, reg::INLINE_CONST, WriteMask::XY, Swizzle::XYZW, Swizzle::XYZW),
            Some(c_cmp_b),
        )),
        // 6: r2.lo = ~r3.lo[0,0,2,2] = [0x0000, 0x0000, 0xFFFF, 0xFFFF]
        Bundle::Alu(AluBundle::single(
            alu16(AluUnit::Vadd, AluOp::Inot, 2, 3, 3, 0x0F, mask_swiz, mask_swiz, SrcMod::NONE, SrcMod::NONE, OutMod::None),
            None,
        )),
        // 7: r4.lo = r1.lo & r3.lo[0,0,2,2] -> [r1.h0=0.25, r1.h1=0.5, 0, 0]
        Bundle::Alu(AluBundle::single(
            alu16(AluUnit::Vadd, AluOp::Iand, 4, 1, 3, 0x0F, Swizzle::XYZW, mask_swiz, SrcMod::NONE, SrcMod::NONE, OutMod::None),
            None,
        )),
        // 8: r2.lo = r1.hi[0,0,1,3] & r2.lo -> [0, 0, r1.h5=0.625, r1.h7=0.875]
        Bundle::Alu(AluBundle::single(
            alu16(AluUnit::Vadd, AluOp::Iand, 2, 1, 2, 0x0F, Swizzle::lanes(0, 0, 1, 3), Swizzle::XYZW, rep_hi, SrcMod::NONE, OutMod::None),
            None,
        )),
        // 9: r4.lo = r4.lo | r2.lo -> [0.25, 0.5, 0.625, 0.875]
        Bundle::Alu(AluBundle::single(
            alu16(AluUnit::Vadd, AluOp::Ior, 4, 4, 2, 0x0F, Swizzle::XYZW, Swizzle::XYZW, SrcMod::NONE, SrcMod::NONE, OutMod::None),
            None,
        )),
        // 10: writeout r4.lo
        Bundle::Alu(AluBundle::writeout_from_f16(4, false, Swizzle::BGRA)),
    ];
    let (first_tag, code_bytes) = encode_bundles(&fs_bundles);
    let expected_rgba = [0.25, 0.5, 0.625, 0.875];
    F16ProbeSpec {
        name: "T_F16_ALU_B",
        vertex: passthrough_pos_vs(),
        fragment: F16ProbeStage { first_tag, work_reg_count: 5, code_bytes },
        varying_meta: Vec::new(),
        varying_stride: 0,
        center_attr1: [0.0; 4],
        expected_rgba,
        expected_bgra8: rgba_to_bgra8(expected_rgba),
    }
}

fn build_mixed_widen_narrow_fs(read_upper: bool) -> Vec<Bundle> {
    // Sentinels in r3: lo = [0.125; 4], hi = [0.25, 0.5, 0.125, 0.875]
    let c_sent = pack_f16x8([0.125, 0.125, 0.125, 0.125, 0.25, 0.5, 0.125, 0.875]);
    let c_r1 = [0.25f32.to_bits(), 0.125f32.to_bits(), 0.75f32.to_bits(), 1.0f32.to_bits()];
    let c_r2 = [0.0f32.to_bits(), 0.5f32.to_bits(), 0.625f32.to_bits(), 0.0f32.to_bits()];

    let mut narrow_lo_all = alu32(AluUnit::Vmul, AluOp::Fmov, 3, reg::UNUSED, 1, WriteMask::XYZW, Swizzle::XYZW, Swizzle::XYZW);
    narrow_lo_all.dest_override = DestOverride::Lower;

    // Single-lane narrow r2.y (0.5) -> r3.lo.y (mask = 0x0C)
    let mut narrow_lo_y = alu32(AluUnit::Vmul, AluOp::Fmov, 3, reg::UNUSED, 2, WriteMask::Y, Swizzle::XYZW, Swizzle::XYZW);
    narrow_lo_y.dest_override = DestOverride::Lower;

    // Single-lane narrow r2.z (0.625) -> r3.hi.z (mask = 0x30)
    let mut narrow_hi_z = alu32(AluUnit::Vmul, AluOp::Fmov, 3, reg::UNUSED, 2, WriteMask::Z, Swizzle::XYZW, Swizzle::XYZW);
    narrow_hi_z.dest_override = DestOverride::Upper;

    let mut bundles = vec![
        Bundle::Alu(AluBundle::single(
            alu16(AluUnit::Vmul, AluOp::Fmov, 3, reg::UNUSED, reg::INLINE_CONST, 0xFF, Swizzle::XYZW, Swizzle::XYZW, SrcMod::NONE, SrcMod::NONE, OutMod::None),
            Some(c_sent),
        )),
        Bundle::Alu(AluBundle::single(
            alu32(AluUnit::Vmul, AluOp::Fmov, 1, reg::UNUSED, reg::INLINE_CONST, WriteMask::XYZW, Swizzle::XYZW, Swizzle::XYZW),
            Some(c_r1),
        )),
        Bundle::Alu(AluBundle::single(
            alu32(AluUnit::Vmul, AluOp::Fmov, 2, reg::UNUSED, reg::INLINE_CONST, WriteMask::XYZW, Swizzle::XYZW, Swizzle::XYZW),
            Some(c_r2),
        )),
        Bundle::Alu(AluBundle::single(narrow_lo_all, None)),
        Bundle::Alu(AluBundle::single(narrow_lo_y, None)),
        Bundle::Alu(AluBundle::single(narrow_hi_z, None)),
    ];

    if !read_upper {
        // r3.lo = [0.25, 0.5, 0.75, 1.0]
        bundles.push(Bundle::Alu(AluBundle::writeout_from_f16(3, false, Swizzle::BGRA)));
    } else {
        // Mixed Bits32 widening Fadd: r4 = r3.hi (half=1, rep_low=1) + [0.125, 0.0, 0.125, 0.0]
        // = [0.25+0.125, 0.5+0.0, 0.625+0.125, 0.875+0.0] = [0.375, 0.5, 0.75, 0.875]
        let c_add = [0.125f32.to_bits(), 0.0f32.to_bits(), 0.125f32.to_bits(), 0.0f32.to_bits()];
        let mut widen_add = alu32(AluUnit::Vadd, AluOp::Fadd, 4, 3, reg::INLINE_CONST, WriteMask::XYZW, Swizzle::XYZW, Swizzle::XYZW);
        widen_add.mod1 = SrcMod::widen(false, false, true);
        bundles.push(Bundle::Alu(AluBundle::single(widen_add, Some(c_add))));
        bundles.push(Bundle::Alu(AluBundle::writeout_from(4, Swizzle::BGRA)));
    }
    bundles
}

/// `T_F16_MIXED_LO`: verifies `DestOverride::Lower` full-half (`0xFF`) and single-lane (`0x0C`)
/// narrowing into `r3.lo` against sentinel neighbors.
pub fn probe_t_f16_mixed_widen_narrow_lo() -> F16ProbeSpec {
    let fs_bundles = build_mixed_widen_narrow_fs(false);
    let (first_tag, code_bytes) = encode_bundles(&fs_bundles);
    let expected_rgba = [0.25, 0.5, 0.75, 1.0];
    F16ProbeSpec {
        name: "T_F16_MIXED_LO",
        vertex: passthrough_pos_vs(),
        fragment: F16ProbeStage { first_tag, work_reg_count: 4, code_bytes },
        varying_meta: Vec::new(),
        varying_stride: 0,
        center_attr1: [0.0; 4],
        expected_rgba,
        expected_bgra8: rgba_to_bgra8(expected_rgba),
    }
}

/// `T_F16_MIXED_HI`: verifies `DestOverride::Upper` single-lane (`0x30`) narrowing into `r3.hi`
/// plus mixed `Bits32` widening `Fadd` (`half=1, rep_low=1`).
pub fn probe_t_f16_mixed_widen_narrow_hi() -> F16ProbeSpec {
    let fs_bundles = build_mixed_widen_narrow_fs(true);
    let (first_tag, code_bytes) = encode_bundles(&fs_bundles);
    let expected_rgba = [0.375, 0.5, 0.75, 0.875];
    F16ProbeSpec {
        name: "T_F16_MIXED_HI",
        vertex: passthrough_pos_vs(),
        fragment: F16ProbeStage { first_tag, work_reg_count: 5, code_bytes },
        varying_meta: Vec::new(),
        varying_stride: 0,
        center_attr1: [0.0; 4],
        expected_rgba,
        expected_bgra8: rgba_to_bgra8(expected_rgba),
    }
}

/// `T_F16_VARY_FMT`: `ST_VARY_32 (0xD4)` + `LD_VARY_32 (0x98)` over `MaliFormat::Rgba16F (0xDF)`
/// (`Perspective`, slot 1) and `MaliFormat::Rg16F (0xCF)` (`Flat`, slot 2).
pub fn probe_t_f16_vary_fmt() -> F16ProbeSpec {
    let c_flat = [0.125f32.to_bits(), 0.25f32.to_bits(), 0, 0];
    let vs_bundles = [
        Bundle::Ldst(LdstBundle::single(LdstWord::ld_attr(0, 0, 0xF))),
        Bundle::Ldst(LdstBundle::single(LdstWord::ld_attr(1, 1, 0xF))),
        Bundle::Alu(AluBundle::single(
            alu32(AluUnit::Vmul, AluOp::Fmov, reg::LDST_DATA, reg::UNUSED, 0, WriteMask::XYZW, Swizzle::XYZW, Swizzle::XYZW),
            None,
        )),
        Bundle::Ldst(LdstBundle::single(LdstWord::st_vary(reg::LDST_DATA, 0, 0xF))),
        Bundle::Alu(AluBundle::single(
            alu32(AluUnit::Vmul, AluOp::Fmov, reg::LDST_DATA, reg::UNUSED, 1, WriteMask::XYZW, Swizzle::XYZW, Swizzle::XYZW),
            None,
        )),
        Bundle::Ldst(LdstBundle::single(LdstWord::st_vary(reg::LDST_DATA, 1, 0xF))),
        Bundle::Alu(AluBundle::single(
            alu32(AluUnit::Vmul, AluOp::Fmov, reg::LDST_DATA, reg::UNUSED, reg::INLINE_CONST, WriteMask::XY, Swizzle::XYZW, Swizzle::XYZW),
            Some(c_flat),
        )),
        Bundle::Ldst(LdstBundle::single(LdstWord::st_vary(reg::LDST_DATA, 2, 0x3))),
    ];
    let (vs_tag, vs_bytes) = encode_bundles(&vs_bundles);

    let fs_bundles = [
        Bundle::Ldst(LdstBundle::single(LdstWord::ld_vary(1, 1, 0xF, VaryInterp::Perspective))),
        Bundle::Ldst(LdstBundle::single(LdstWord::ld_vary(2, 2, 0x3, VaryInterp::Flat))),
        Bundle::Alu(AluBundle::single(
            alu32(AluUnit::Vadd, AluOp::Fadd, 1, 1, 2, WriteMask::XY, Swizzle::XYZW, Swizzle::XYZW),
            None,
        )),
        Bundle::Alu(AluBundle::writeout_from(1, Swizzle::BGRA)),
    ];
    let (fs_tag, fs_bytes) = encode_bundles(&fs_bundles);

    let center_attr1 = [0.25, 0.375, 0.75, 1.0];
    let expected_rgba = [0.375, 0.625, 0.75, 1.0];
    F16ProbeSpec {
        name: "T_F16_VARY_FMT",
        vertex: F16ProbeStage { first_tag: vs_tag, work_reg_count: 2, code_bytes: vs_bytes },
        fragment: F16ProbeStage { first_tag: fs_tag, work_reg_count: 3, code_bytes: fs_bytes },
        varying_meta: vec![
            F16ProbeVaryingDesc { slot: 1, format: MaliFormat::Rgba16F, swizzle: swizzle::RGBA, byte_offset: 0 },
            F16ProbeVaryingDesc { slot: 2, format: MaliFormat::Rg16F, swizzle: swizzle::RG01, byte_offset: 8 },
        ],
        varying_stride: 12,
        center_attr1,
        expected_rgba,
        expected_bgra8: rgba_to_bgra8(expected_rgba),
    }
}

/// `T_F16_VARY_16`: `ST_VARY_16 (0xD5)` + `LD_VARY_16 (0x99)` loading slot 1 (`Rgba16F`,
/// `Perspective`) into `r1.lo` (`mask4=0x3, swiz=0x44`) and slot 2 (`Rg16F`, `Flat`) into `r1.hi`
/// (`mask4=0xC, swiz=0x44`), verifying interpolation and non-clobbering of `r1.lo`.
pub fn probe_t_f16_vary_16_with_st_mask(st_mask4_slot1: u8, st_mask4_slot2: u8) -> F16ProbeSpec {
    let (name, varying_stride) = match st_mask4_slot1 {
        0xF => ("T_F16_VARY_16_MASKF", 16),
        _ => ("T_F16_VARY_16", 12),
    };
    let c_flat_h = pack_f16x8([0.125, 0.25, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0]);
    let mut narrow_to_r27 = alu32(
        AluUnit::Vmul,
        AluOp::Fmov,
        reg::LDST_DATA,
        reg::UNUSED,
        1,
        WriteMask::XYZW,
        Swizzle::XYZW,
        Swizzle::XYZW,
    );
    narrow_to_r27.dest_override = DestOverride::Lower;

    let vs_bundles = [
        Bundle::Ldst(LdstBundle::single(LdstWord::ld_attr(0, 0, 0xF))),
        Bundle::Ldst(LdstBundle::single(LdstWord::ld_attr(1, 1, 0xF))),
        Bundle::Alu(AluBundle::single(
            alu32(AluUnit::Vmul, AluOp::Fmov, reg::LDST_DATA, reg::UNUSED, 0, WriteMask::XYZW, Swizzle::XYZW, Swizzle::XYZW),
            None,
        )),
        Bundle::Ldst(LdstBundle::single(LdstWord::st_vary(reg::LDST_DATA, 0, 0xF))),
        Bundle::Alu(AluBundle::single(narrow_to_r27, None)),
        Bundle::Ldst(LdstBundle::single(LdstWord::st_vary_16(reg::LDST_DATA, 1, st_mask4_slot1))),
        Bundle::Alu(AluBundle::single(
            alu16(AluUnit::Vmul, AluOp::Fmov, reg::LDST_DATA, reg::UNUSED, reg::INLINE_CONST, 0x0F, Swizzle::XYZW, Swizzle::XYZW, SrcMod::NONE, SrcMod::NONE, OutMod::None),
            Some(c_flat_h),
        )),
        Bundle::Ldst(LdstBundle::single(LdstWord::st_vary_16(reg::LDST_DATA, 2, st_mask4_slot2))),
    ];
    let (vs_tag, vs_bytes) = encode_bundles(&vs_bundles);

    let rep_hi = SrcMod { rep_high: true, ..SrcMod::NONE };
    let fs_bundles = [
        Bundle::Ldst(LdstBundle::single(LdstWord::ld_vary_16(1, 1, 0x3, VaryInterp::Perspective))),
        Bundle::Ldst(LdstBundle::single(LdstWord::ld_vary_16(1, 2, 0xC, VaryInterp::Flat))),
        // r2.h0..h1 = r1.h0..h1 + r1.h4..h5 = [0.25 + 0.125, 0.375 + 0.25] = [0.375, 0.625]
        Bundle::Alu(AluBundle::single(
            alu16(AluUnit::Vadd, AluOp::Fadd, 2, 1, 1, 0x03, Swizzle::XYZW, Swizzle::lanes(0, 1, 0, 1), SrcMod::NONE, rep_hi, OutMod::None),
            None,
        )),
        // r2.h2..h3 = r1.h2..h3 = [0.75, 1.0] (proves LD_VARY_16 into r1.hi did not clobber r1.lo!)
        Bundle::Alu(AluBundle::single(
            alu16(AluUnit::Vmul, AluOp::Fmov, 2, reg::UNUSED, 1, 0x0C, Swizzle::XYZW, Swizzle::XYZW, SrcMod::NONE, SrcMod::NONE, OutMod::None),
            None,
        )),
        Bundle::Alu(AluBundle::writeout_from_f16(2, false, Swizzle::BGRA)),
    ];
    let (fs_tag, fs_bytes) = encode_bundles(&fs_bundles);

    let center_attr1 = [0.25, 0.375, 0.75, 1.0];
    let expected_rgba = [0.375, 0.625, 0.75, 1.0];
    F16ProbeSpec {
        name,
        vertex: F16ProbeStage { first_tag: vs_tag, work_reg_count: 2, code_bytes: vs_bytes },
        fragment: F16ProbeStage { first_tag: fs_tag, work_reg_count: 3, code_bytes: fs_bytes },
        varying_meta: vec![
            F16ProbeVaryingDesc { slot: 1, format: MaliFormat::Rgba16F, swizzle: swizzle::RGBA, byte_offset: 0 },
            F16ProbeVaryingDesc { slot: 2, format: MaliFormat::Rg16F, swizzle: swizzle::RG01, byte_offset: 8 },
        ],
        varying_stride,
        center_attr1,
        expected_rgba,
        expected_bgra8: rgba_to_bgra8(expected_rgba),
    }
}

/// Default `T_F16_VARY_16` probe using 32-bit word masks (`0x3` for 4×`f16`, `0x1` for 2×`f16`).
pub fn probe_t_f16_vary_16() -> F16ProbeSpec {
    probe_t_f16_vary_16_with_st_mask(0x3, 0x1)
}

/// `T_F16_VARY_16_MASKF`: `T_F16_VARY_16` with slot 1 stored under `ST_VARY_16` `mask4=0xF`
/// (the plan's `0x3` vs `0xF` check) and a 16 B stride.
pub fn probe_t_f16_vary_16_mask_f() -> F16ProbeSpec {
    probe_t_f16_vary_16_with_st_mask(0xF, 0x1)
}

/// Return all mandatory Mali-T860 r2p0 `f16` silicon micro-probes in execution order.
pub fn all_f16_probes() -> Vec<F16ProbeSpec> {
    vec![
        probe_t_f16_alu_fma(),
        probe_t_f16_alu_mask_select(),
        probe_t_f16_mixed_widen_narrow_lo(),
        probe_t_f16_mixed_widen_narrow_hi(),
        probe_t_f16_vary_fmt(),
        probe_t_f16_vary_16(),
        probe_t_f16_vary_16_mask_f(),
    ]
}

#[cfg(test)]
mod tests {
    use super::*;

    fn format_lanes(f: MaliFormat) -> Option<u8> {
        (1..=4).find(|&n| MaliFormat::lanes_for(n, true) == f)
    }

    /// The probe set is what the silicon gate runs: every family of the plan, unique names,
    /// pixels a `<= 1` LSB check can hold to, and varying records the descriptors can address.
    #[test]
    fn f16_probe_specs_are_complete_and_self_consistent() {
        let probes = all_f16_probes();
        for family in ["T_F16_ALU_", "T_F16_MIXED_", "T_F16_VARY_FMT", "T_F16_VARY_16"] {
            assert!(probes.iter().any(|p| p.name.starts_with(family)), "no {family} probe");
        }
        let mut names: Vec<&str> = probes.iter().map(|p| p.name).collect();
        names.sort_unstable();
        names.dedup();
        assert_eq!(names.len(), probes.len(), "probe names repeat");

        for p in &probes {
            // Expected colours are exact halves, so the f16 path has no rounding to excuse.
            for c in p.expected_rgba.into_iter().chain(p.center_attr1) {
                assert_eq!(f16_to_f32(f32_to_f16(c)), c, "{}: {c} is not exact in f16", p.name);
            }
            assert_eq!(p.expected_bgra8, rgba_to_bgra8(p.expected_rgba), "{}: BGRA8 expectation", p.name);
            for stage in [&p.vertex, &p.fragment] {
                assert_eq!(stage.code_bytes.len() % 16, 0, "{}: code is whole quadwords", p.name);
                let decoded = decode_stream(stage.first_tag, &stage.code_bytes).expect("probe code decodes");
                assert!(!decoded.is_empty() && stage.work_reg_count >= 1, "{}: empty stage", p.name);
            }

            assert_eq!(p.varying_stride % 4, 0, "{}: stride {} not 4-byte aligned", p.name, p.varying_stride);
            assert_eq!(p.varying_meta.is_empty(), p.varying_stride == 0, "{}: varyings without a stride", p.name);
            let mut end = 0;
            for v in &p.varying_meta {
                let lanes = format_lanes(v.format).unwrap_or_else(|| panic!("{}: slot {} is not a 16F format", p.name, v.slot));
                assert_eq!(v.byte_offset % 2, 0, "{}: slot {} offset", p.name, v.slot);
                assert!(v.byte_offset >= end, "{}: slot {} overlaps the slot before", p.name, v.slot);
                end = v.byte_offset + 2 * u32::from(lanes);
            }
            assert!(end <= p.varying_stride, "{}: varyings end at {end}, stride {}", p.name, p.varying_stride);
        }
    }

    /// The two `ST_VARY_16` mask probes differ in slot 1's mask and the stride only, and the
    /// `0xF` one leaves room for a spill of 16 B without reaching the next vertex.
    #[test]
    fn vary_16_mask_probes_differ_only_in_mask_and_stride() {
        let (a, b) = (probe_t_f16_vary_16(), probe_t_f16_vary_16_mask_f());
        assert_eq!((a.varying_stride, b.varying_stride), (12, 16));
        assert_eq!((a.expected_bgra8, &a.fragment, &a.varying_meta), (b.expected_bgra8, &b.fragment, &b.varying_meta));
        let st_masks = |p: &F16ProbeSpec| -> Vec<u8> {
            decode_stream(p.vertex.first_tag, &p.vertex.code_bytes)
                .unwrap()
                .into_iter()
                .filter_map(|(_, _, b)| match b {
                    Bundle::Ldst(l) => Some([l.op0, l.op1]),
                    _ => None,
                })
                .flatten()
                .filter(|w| w.op == LdstOp::StVary16)
                .map(|w| w.mask4)
                .collect()
        };
        assert_eq!(st_masks(&a), [0x3, 0x1]);
        assert_eq!(st_masks(&b), [0xF, 0x1]);
        let slot1 = &b.varying_meta[0];
        assert!(slot1.byte_offset + 16 <= b.varying_stride, "a 16 B spill of slot 1 leaves the vertex record");
    }

    #[test]
    fn f16_probe_helpers() {
        assert_eq!(pack_f16x8([1.0, 0.5, 0.0, -2.0, 0.25, 0.125, 65504.0, 0.75]), [0x3800_3C00, 0xC000_0000, 0x3000_3400, 0x3A00_7BFF]);
        assert_eq!(rgba_to_bgra8([1.0, 0.5, 0.0, 2.0]), [0, 128, 255, 255]);
        assert!(check_bgra8_within_1_lsb([10, 20, 30, 40], [11, 19, 30, 40]));
        assert!(!check_bgra8_within_1_lsb([10, 20, 30, 40], [12, 20, 30, 40]));
    }
}
