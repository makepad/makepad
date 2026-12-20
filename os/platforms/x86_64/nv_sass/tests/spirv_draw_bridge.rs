#![forbid(unsafe_code)]

#[path = "../../../../../platform/shader/tests/ir_draw_bridge.rs"]
mod bridge;

use bridge::Case;
use makepad_os_nv_sass::isa::{disasm::decode, TexDim, TexLod, ATTR_GENERIC, ATTR_INSTANCE_ID, ATTR_POSITION, ATTR_VERTEX_ID};
use makepad_os_nv_sass::sph::SPH_TARGETS;
use makepad_os_nv_sass::{compile_draw, CompileOptions, CompiledDraw, CompiledStage, DrawIo, Interp, Opc, SassArch, Stage};

fn opcodes(stage: &CompiledStage) -> Vec<Opc> {
    stage.words.iter().enumerate().map(|(i, word)| decode(*word, 16 * i as u32).unwrap().inst.opc).collect()
}

fn compile(case: Case) -> CompiledDraw {
    let (inputs, varyings, interp, targets, kills) = match &case {
        Case::Tint => (8, 4, Interp::Perspective, 1, false),
        Case::Instanced => (8, 1, Interp::Flat, 2, true),
        Case::Textured => (6, 2, Interp::Perspective, 1, false),
    };
    let (ir, info) = bridge::draw(case);
    let io = DrawIo::from_info(&info).unwrap();
    let opts = CompileOptions { arch: SassArch::Sm120, ..Default::default() };
    let draw = compile_draw(&ir, info.vertex, info.fragment, &io, opts).unwrap();
    let (vs, fs) = (&draw.vertex, &draw.fragment);
    for (stage, program) in [(Stage::Vertex, vs), (Stage::Fragment, fs)] {
        assert!(!program.words.is_empty());
        assert!((1..=opts.max_regs).contains(&program.reg_count));
        program.sph.validate(stage).unwrap();
    }
    for c in 0..4 {
        assert!(vs.sph.vertex_output(ATTR_POSITION + 4 * c));
    }
    for c in 0..inputs {
        assert!(vs.sph.vertex_input(ATTR_GENERIC + 4 * c), "input word {c}");
    }
    for c in 0..varyings {
        let addr = ATTR_GENERIC + 4 * c;
        assert!(vs.sph.vertex_output(addr));
        assert_eq!(fs.sph.pixel_input(addr), Some(interp));
    }
    for t in 0..SPH_TARGETS {
        assert_eq!(fs.sph.target_mask(t), if t < targets { 0xf } else { 0 });
    }
    assert_eq!((fs.kills, fs.sph.kills()), (kills, kills));
    assert!(!vs.kills && !vs.sph.kills());
    draw
}

#[test]
fn tinted_triangle() {
    let draw = compile(Case::Tint);
    let vertex = opcodes(&draw.vertex);
    // A SPIR-V return must reach the stage's attribute stores before EXIT.
    let exit = vertex.iter().position(|op| *op == Opc::Exit).unwrap();
    let store = vertex.iter().rposition(|op| matches!(op, Opc::Ast { .. })).unwrap();
    assert!(store < exit);
    let fragment = opcodes(&draw.fragment);
    for offset in [0, 4, 8, 12] {
        assert!(fragment.contains(&Opc::Ldc { offset, wide: false }));
    }
}

#[test]
fn instanced_quad_with_discard_and_two_targets() {
    let draw = compile(Case::Instanced);
    assert!(draw.vertex.sph.vertex_input(ATTR_VERTEX_ID));
    assert!(draw.vertex.sph.vertex_input(ATTR_INSTANCE_ID));
    assert!(draw.fragment.sph.pixel_reads_position(ATTR_POSITION));
    assert!(opcodes(&draw.fragment).contains(&Opc::Kill));
}

#[test]
fn textured_quad() {
    let draw = compile(Case::Textured);
    let fragment = opcodes(&draw.fragment);
    assert!(fragment.contains(&Opc::Tex { dim: TexDim::D2, lod: TexLod::Auto, shadow: false }));
    // Handle followed by width and height in constant bank 0.
    for offset in [0, 4, 8] {
        assert!(fragment.contains(&Opc::Ldc { offset, wide: false }));
    }
}
