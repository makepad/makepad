#![forbid(unsafe_code)]

#[path = "../../../../../platform/shader/tests/ir_draw_bridge.rs"]
mod bridge;

use bridge::{draw, Case};
use makepad_os_amd_isa::{
    collect_varyings, compile_draw, decode_stream, AmdArch, CompiledStage, ExpTarget, Inst,
    InterpMode, MimgOp, MubufOp, SoppOp, VinterpOp,
};

fn checked_code(arch: AmdArch, stage: &CompiledStage) -> Vec<Inst> {
    assert_eq!(stage.arch, arch);
    assert!(!stage.code_words.is_empty());
    assert!((1..=256).contains(&stage.vgpr_count));
    assert!((1..=106).contains(&stage.sgpr_count));
    assert_eq!(stage.rsrc1, arch.compute_rsrc1(stage.vgpr_count, stage.sgpr_count));
    let code: Vec<_> = decode_stream(arch, &stage.code_words).unwrap().into_iter().map(|(_, i)| i).collect();
    assert!(matches!(code.last(), Some(Inst::Sopp { op: SoppOp::Endpgm, .. })));
    code
}

#[test]
fn spirv_draw_rdna2_and_rdna3() {
    for case in [Case::Tint, Case::Instanced, Case::Textured] {
        let (ir, info) = draw(case);
        let (lanes, mode) = match case {
            Case::Tint => (4, InterpMode::Perspective),
            Case::Instanced => (1, InterpMode::Flat),
            Case::Textured => (2, InterpMode::Perspective),
        };
        // The driver programs one SPI_PS_INPUT_CNTL register per varying slot.
        assert_eq!(collect_varyings(&info), [(0, lanes, mode)]);
        let mask = (1u8 << lanes) - 1;
        for arch in [AmdArch::Gfx10_3Rdna2, AmdArch::Gfx11Rdna3] {
            let compiled = compile_draw(arch, &ir, &info).unwrap_or_else(|e| panic!("{case:?} {arch:?}: {e}"));
            let vs = checked_code(arch, &compiled.vertex);
            let ps = checked_code(arch, &compiled.fragment);
            assert!(vs.iter().any(|i| matches!(i, Inst::Exp { target: ExpTarget::Pos(0), en: 15, .. })));
            assert!(vs.iter().any(|i| matches!(i, Inst::Exp { target: ExpTarget::Param(0), en, done: true, .. } if *en == mask)));
            assert!(ps.iter().any(|i| matches!(i, Inst::Exp { target: ExpTarget::Mrt(0), en: 15, .. })));

            let mut first = 0u8;
            let mut inputs = 0u8;
            for inst in &ps {
                if let Inst::Vinterp { op, attr, attr_chan, .. } = *inst {
                    assert_eq!(attr, 0);
                    assert_eq!(op == VinterpOp::MovF32, mode == InterpMode::Flat);
                    if op == VinterpOp::P1F32 {
                        first |= 1 << attr_chan;
                    } else {
                        inputs |= 1 << attr_chan;
                    }
                }
            }
            assert_eq!(first, if mode == InterpMode::Flat { 0 } else { mask });
            assert_eq!(inputs, mask);
            let instanced = case == Case::Instanced;
            assert_eq!(compiled.fragment.reads_fragcoord, instanced);
            assert_eq!(compiled.fragment.uses_discard, instanced);
            let ena = (1 << 1) | if instanced { 0xf << 8 } else { 0 };
            assert_eq!(compiled.fragment.ps_input_ena, ena);
            assert_eq!(compiled.fragment.ps_input_addr, ena);

            let loads_word = |at: u16| ps.iter().any(|i| matches!(i,
                Inst::Mubuf { op: MubufOp::BufferLoadDword, offset, .. } if *offset == at));
            match case {
                Case::Tint => assert!([0, 4, 8, 12].into_iter().all(loads_word)),
                Case::Instanced => assert!(vs.iter().any(|i| matches!(i,
                    Inst::Mubuf { op: MubufOp::BufferLoadDwordX4, idxen: true, vaddr: 1, .. }))),
                Case::Textured => {
                    assert!([4, 8].into_iter().all(loads_word));
                    assert!(ps.iter().any(|i| matches!(i, Inst::Mimg { op: MimgOp::ImageSample, dmask: 15, .. })));
                }
            }
        }
    }
}
