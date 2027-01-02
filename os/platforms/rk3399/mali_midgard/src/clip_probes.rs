//! Mali-T860 micro-probes for fragment discard and varying placement, in the
//! [`F16ProbeSpec`] form that `/mali/verify` draws and reads back.
//!
//! Every shader that clips with `discard()` also carries four-lane varyings at record offsets
//! that are 4 modulo 8, so a missing draw cannot tell the two apart. These probes vary one of
//! them at a time:
//! - `T_CLIP_*`: a 16-byte aligned record; the renderer state's discard properties, a discard
//!   that is never taken, and one that always is.
//! - `T_VARY_*`: no discard; a four-lane varying at record offset 4, 8, 12 or 20 behind filler
//!   lanes whose values differ from its own, so a displaced fetch names its displacement.
//! - `T_STROKE`: a clip rectangle at offset 20 that decides a discard, as stroke shaders do.

use makepad_os_mali::desc::{swizzle, MaliFormat};

use crate::f16_probes::{encode_bundles, rgba_to_bgra8, F16ProbeSpec, F16ProbeStage, F16ProbeVaryingDesc};
use crate::isa::*;

#[derive(Clone, Debug, PartialEq)]
pub struct ClipProbe {
    pub spec: F16ProbeSpec,
    /// The fragment stage's `uses_discard`, which selects its renderer state properties.
    pub uses_discard: bool,
    /// Every fragment is discarded: the pass clear color must show.
    pub killed: bool,
}

/// Attribute 1 at every vertex, and the color of a correct probe unless stated otherwise.
const COLOR: [f32; 4] = [0.25, 0.375, 0.75, 1.0];
const FILL_A: [f32; 4] = [0.125, 0.0625, 0.5, 0.875];
const FILL_B: [f32; 4] = [0.4375, 0.5625, 0.6875, 0.8125];
const FILL_C: [f32; 4] = [0.625, 0.1875, 0.3125, 0.9375];

/// A varying's lanes, its interpolation and its value, `None` for attribute 1.
type Vary = (u8, VaryInterp, Option<[f32; 4]>);
const ALIGNED: &[Vary] = &[(4, VaryInterp::Flat, None)];
const AT_20: &[Vary] = &[
    (4, VaryInterp::Perspective, Some(FILL_A)),
    (1, VaryInterp::Perspective, Some(FILL_B)),
    (4, VaryInterp::Flat, None),
];

#[derive(Clone, Copy, PartialEq, Eq)]
enum Discard {
    Absent,
    Never,
    Always,
}

fn alu(unit: AluUnit, op: AluOp, dst: u8, src: [(u8, Swizzle); 2], mask: WriteMask) -> VectorAlu {
    VectorAlu {
        unit,
        op,
        reg_mode: RegMode::Bits32,
        dest_override: DestOverride::None,
        dst,
        src1: src[0].0,
        src2: src[1].0,
        has_inline_const: src.iter().any(|s| s.0 == reg::INLINE_CONST),
        mask,
        swizzle1: src[0].1,
        swizzle2: src[1].1,
        mod1: SrcMod::NONE,
        mod2: SrcMod::NONE,
        outmod: OutMod::None,
    }
}

fn mov(dst: u8, src: u8, swiz: Swizzle, constant: Option<[f32; 4]>) -> Bundle {
    let mov = alu(AluUnit::Vmul, AluOp::Fmov, dst, [(reg::UNUSED, Swizzle::XYZW), (src, swiz)], WriteMask::XYZW);
    Bundle::Alu(AluBundle::single(mov, constant.map(|c| c.map(f32::to_bits))))
}

/// `if r1.a < r1.b { discard }` with the bundles the compiler emits for it: a compare, a branch
/// over the discard on its negation, the discard, and a bundle for the branch to land on.
fn discard_if_less(a: Swizzle, b: Swizzle) -> [Bundle; 4] {
    let less = alu(AluUnit::Vadd, AluOp::Flt, 2, [(1, a), (1, b)], WriteMask::X);
    let nonzero = alu(AluUnit::Vadd, AluOp::Ine, reg::SELECT, [(2, Swizzle::XXXX), (reg::INLINE_CONST, Swizzle::XXXX)], WriteMask::XYZW);
    let land = mov(3, 1, Swizzle::XYZW, None);
    let mut skip = AluBundle::single(nonzero, Some([0; 4]));
    let mut kill = AluBundle::empty();
    kill.branch = Some(BranchExtended::discard(BranchCond::Always));
    skip.branch = Some(BranchExtended {
        op: BranchOp::Jump,
        cond: BranchCond::IfFalse,
        dest_tag: land.tag(),
        offset: kill.quadwords() as i32,
    });
    [Bundle::Alu(AluBundle::single(less, None)), Bundle::Alu(skip), Bundle::Alu(kill), land]
}

fn stage(bundles: &[Bundle]) -> F16ProbeStage {
    let (first_tag, code_bytes) = encode_bundles(bundles);
    F16ProbeStage { first_tag, work_reg_count: 4, code_bytes }
}

/// Packs `varyings` back to back in slot order, as the compiler does, and stores them in the
/// vertex stage. `fragment` starts from nothing loaded.
fn probe(name: &'static str, varyings: &[Vary], fragment: &[Bundle], expected_rgba: [f32; 4]) -> ClipProbe {
    let mut vs = vec![
        Bundle::Ldst(LdstBundle::single(LdstWord::ld_attr(0, 0, 0xF))),
        Bundle::Ldst(LdstBundle::single(LdstWord::ld_attr(1, 1, 0xF))),
        mov(reg::LDST_DATA, 0, Swizzle::XYZW, None),
        Bundle::Ldst(LdstBundle::single(LdstWord::st_vary(reg::LDST_DATA, 0, 0xF))),
    ];
    let mut varying_meta = Vec::new();
    let mut varying_stride = 0;
    for (slot, &(lanes, _, value)) in (1..).zip(varyings) {
        vs.push(mov(reg::LDST_DATA, if value.is_some() { reg::INLINE_CONST } else { 1 }, Swizzle::XYZW, value));
        vs.push(Bundle::Ldst(LdstBundle::single(LdstWord::st_vary(reg::LDST_DATA, slot, (1 << lanes) - 1))));
        let swizzle = [swizzle::R001, swizzle::RG01, swizzle::RGB1, swizzle::RGBA][usize::from(lanes) - 1];
        varying_meta.push(F16ProbeVaryingDesc {
            slot,
            format: MaliFormat::f32_lanes(lanes),
            swizzle,
            byte_offset: varying_stride,
        });
        varying_stride += u32::from(lanes) * 4;
    }
    ClipProbe {
        spec: F16ProbeSpec {
            name,
            vertex: stage(&vs),
            fragment: stage(fragment),
            varying_meta,
            varying_stride,
            center_attr1: COLOR,
            expected_rgba,
            expected_bgra8: rgba_to_bgra8(expected_rgba),
        },
        uses_discard: false,
        killed: false,
    }
}

fn load(varyings: &[Vary], slot: u16) -> Bundle {
    let (lanes, interp, _) = varyings[usize::from(slot) - 1];
    Bundle::Ldst(LdstBundle::single(LdstWord::ld_vary(1, slot, (1 << lanes) - 1, interp)))
}

/// Loads the last varying into `r1`, may discard on it, and writes it out.
fn show_last(name: &'static str, varyings: &[Vary], discard: Discard, uses_discard: bool) -> ClipProbe {
    let mut fs = vec![load(varyings, varyings.len() as u16)];
    match discard {
        Discard::Absent => fs.push(mov(3, 1, Swizzle::XYZW, None)),
        Discard::Never => fs.extend(discard_if_less(Swizzle::YYYY, Swizzle::XXXX)),
        Discard::Always => fs.extend(discard_if_less(Swizzle::XXXX, Swizzle::YYYY)),
    }
    fs.push(Bundle::Alu(AluBundle::writeout_from(3, Swizzle::BGRA)));
    ClipProbe { uses_discard, killed: discard == Discard::Always, ..probe(name, varyings, &fs, COLOR) }
}

/// One lane from each varying around the one at offset 20: a store or fetch that moves it to an
/// aligned address leaves its neighbours wrong even when it reads its own value back.
fn neighbours() -> ClipProbe {
    let mut varyings = AT_20.to_vec();
    varyings.push((4, VaryInterp::Flat, Some(FILL_C)));
    let lane = |dst, src| {
        let mask = [WriteMask::X, WriteMask::Y, WriteMask::Z, WriteMask::W][dst];
        Bundle::Alu(AluBundle::single(alu(AluUnit::Vmul, AluOp::Fmov, 3, [(reg::UNUSED, Swizzle::XYZW), (1, Swizzle::splat(src))], mask), None))
    };
    let fs = [
        load(&varyings, 1), lane(0, 3),
        load(&varyings, 2), lane(1, 0),
        load(&varyings, 3), lane(2, 3),
        load(&varyings, 4), lane(3, 0),
        Bundle::Alu(AluBundle::writeout_from(3, Swizzle::BGRA)),
    ];
    probe("T_VARY_NEIGHBOURS_20", &varyings, &fs, [FILL_A[3], FILL_B[0], COLOR[3], FILL_C[0]])
}

/// `T_CLIP_NEVER` with the writeout branch spelled out as the hardware passed it: back to its own
/// bundle, so that a tile buffer that is not ready the first time gets the color on a retry.
fn never_with_repeated_writeout() -> ClipProbe {
    let mut fs = vec![load(ALIGNED, 1)];
    fs.extend(discard_if_less(Swizzle::YYYY, Swizzle::XXXX));
    let mut write = AluBundle::writeout_from(3, Swizzle::BGRA);
    write.branch = Some(BranchExtended {
        op: BranchOp::WriteOut,
        cond: BranchCond::Always,
        dest_tag: write.tag(),
        offset: -(write.quadwords() as i32),
    });
    fs.push(Bundle::Alu(write));
    ClipProbe { uses_discard: true, ..probe("T_CLIP_NEVER_REPEAT", ALIGNED, &fs, COLOR) }
}

/// The probes in drawing order.
pub fn all_clip_probes() -> Vec<ClipProbe> {
    use VaryInterp::{Flat, Perspective};
    let filler = |lanes| (lanes, Perspective, Some(FILL_A));
    let mut perspective_20 = AT_20.to_vec();
    perspective_20[2].1 = Perspective;
    vec![
        show_last("T_CLIP_CONTROL", ALIGNED, Discard::Absent, false),
        show_last("T_CLIP_STATE_ONLY", ALIGNED, Discard::Absent, true),
        show_last("T_CLIP_NEVER_NO_STATE", ALIGNED, Discard::Never, false),
        show_last("T_CLIP_NEVER", ALIGNED, Discard::Never, true),
        show_last("T_CLIP_ALWAYS", ALIGNED, Discard::Always, true),
        show_last("T_VARY_FLAT_4", &[filler(1), (4, Flat, None)], Discard::Absent, false),
        show_last("T_VARY_FLAT_8", &[filler(2), (4, Flat, None)], Discard::Absent, false),
        show_last("T_VARY_FLAT_12", &[filler(3), (4, Flat, None)], Discard::Absent, false),
        show_last("T_VARY_FLAT_20", AT_20, Discard::Absent, false),
        show_last("T_VARY_PERSPECTIVE_20", &perspective_20, Discard::Absent, false),
        neighbours(),
        show_last("T_STROKE", AT_20, Discard::Never, true),
        never_with_repeated_writeout(),
    ]
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The writeout every shader gets is, byte for byte, the one `T_CLIP_NEVER_REPEAT` spells out.
    #[test]
    fn compiler_writeout_is_the_repeating_one() {
        let probes = all_clip_probes();
        let fragment = |name| &probes.iter().find(|p| p.spec.name == name).unwrap().spec.fragment;
        assert_eq!(fragment("T_CLIP_NEVER"), fragment("T_CLIP_NEVER_REPEAT"));
    }
}
