//! Slice 6B on the CPU: the graphics instructions' encodings, the program header's bytes, the
//! allocator's pinned registers, and draw shaders through the one lowering. Runs on any host;
//! the compute-oracle test also runs its kernels on an sm_120 device when there is one.

mod common;

use common::cuda_ffi::cuda;
use common::*;
use makepad_os_nv_sass::gfx::{compile_stage, DrawIo, Interp, Stage};
use makepad_os_nv_sass::isa::disasm::{decode, text};
use makepad_os_nv_sass::isa::*;
use makepad_os_nv_sass::mir::{Block, MInst, MNode, MirFunc, VRef};
use makepad_os_nv_sass::sched;
use makepad_os_nv_sass::sph::{Sph, SPH_BYTES};
use makepad_os_nv_sass::{cf_reconv, compile_draw, compile_mir_pinned, lower, lower_ir, opt, regalloc, CompileOptions, CompiledDraw, SchedMode};
use makepad_script::makepad_shader::shader_ir::IrModule;
use makepad_script::makepad_shader::shader_ir_compute::ComputeLayout;
use makepad_script::makepad_shader::shader_ir_draw::{build_sass_entries, SassDrawInfo};
use makepad_script::shader_backend::ShaderBackend;
use makepad_script::shader_ir_draw::{compile_draw_shader_ir_with, IrCompileOptions};
use makepad_script::*;
use std::collections::HashMap;

const MODES: [SchedMode; 2] = [SchedMode::Conservative, SchedMode::DependencyGraph];
const CTRL_FREE: u64 = (1 << 41) - 1;

fn sm120() -> &'static dyn SassIsa {
    isa_for(SassArch::Sm120).unwrap()
}

/// A Splash draw shader (an object with `vertex` and `fragment`) as IR with its SASS entries.
fn splash_draw(src: &str) -> Result<(IrModule, SassDrawInfo), String> {
    let mut host = ScriptVmHost::new(0i32, ());
    let mut vm = ScriptVm { host: host.host_context(), bx: Box::new(ScriptVmBase::new()) };
    vm.capture_errors();
    let code = format!("use mod.pod.*\nuse mod.math.*\nuse mod.shader\n{src}");
    let value = vm.eval(ScriptMod::new("", "", "draw.splash", 0, 0, &code, &[]));
    let errors = vm.take_errors();
    if !errors.is_empty() {
        return Err(format!("splash: {errors:?}"));
    }
    let obj = value.as_object().ok_or("the document must evaluate to a draw shader object")?;
    let output = compile_draw_shader_ir_with(&mut vm, obj, &IrCompileOptions::new(ShaderBackend::Metal, false, false, false, false));
    if output.has_errors {
        return Err(output.errors.join("\n"));
    }
    let mut ir = output.ir.clone();
    let info = build_sass_entries(&output, &mut ir, &vm)?;
    Ok((ir, info))
}

fn compile_splash_draw(src: &str, sched_mode: SchedMode) -> Result<CompiledDraw, String> {
    let (ir, info) = splash_draw(src)?;
    compile_draw(&ir, info.vertex, info.fragment, &DrawIo::from_info(&info)?, CompileOptions { sched_mode, ..Default::default() })
}

fn opcodes(words: &[SassWord]) -> Vec<Opc> {
    words.iter().enumerate().map(|(k, w)| decode(*w, 16 * k as u32).unwrap().inst.opc).collect()
}

/// The shader the stage tests share: a unit quad placed by an instance rectangle, a varying,
/// an instance colour the fragment stage reads, a uniform, and math both stages run.
const QUAD: &str = r#"{
    geom: shader.vertex_buffer(vec2f, nil)
    vertex_pos: shader.vertex_position(vec4f)
    pixel: shader.fragment_output(0, vec4f)
    rect: shader.instance(vec4f)
    tint: shader.instance(vec4f)
    gain: shader.uniform(f32)
    uv: shader.varying(vec2f)
    vertex: fn() {
        self.uv = self.geom
        let p = self.rect.xy + self.geom * self.rect.zw
        self.vertex_pos = vec4f(p.x * 2.0 - 1.0, p.y * 2.0 - 1.0, 0.0, 1.0)
    }
    fragment: fn() {
        let uv = self.uv
        let tint = self.tint
        let gain = self.gain
        let d = uv - vec2f(0.5, 0.5)
        let r = sqrt(dot(d, d))
        let k = clamp(1.0 - r * gain, 0.0, 1.0)
        self.pixel = tint * vec4f(k, k * k, exp(-r), 1.0) + vec4f(sin(uv.x * 6.0) * 0.125)
    }
}"#;

fn inst(opc: Opc, d: Option<u8>, a: Option<u8>, b: Src<u8>, c: Option<u8>) -> PhysInst {
    let mut i = Inst::new(opc);
    (i.d, i.a, i.b, i.c) = (d, a, b, c);
    i
}

#[test]
fn quad_derivatives_use_fixed_stalls_without_scoreboards() {
    for ops in [SWZ_DDX, SWZ_DDY] {
        let diff = inst(Opc::FSwzAdd { ops }, Some(3), Some(1), Src::Zero, Some(2));
        let scale = inst(Opc::FMul { rz: false }, Some(1), Some(3), Src::Reg(4), None);
        assert!(!diff.opc.is_var_latency());
        let block = Block { insts: vec![diff, scale] };
        let mut s = sched::schedule(&[block], sm120(), SchedMode::DependencyGraph).unwrap();
        sched::verify_schedule(&s, sm120()).unwrap();
        let code = &mut s[0].insts;
        assert_eq!((code[0].0, code[1].0), (diff, scale));
        assert_eq!((code[0].1.wr_bar, code[0].1.rd_bar), (SB_NONE, SB_NONE));
        assert_eq!(code[1].1.wait_mask, 0);
        assert_eq!(code[0].1.stall, 6);
        code[0].1.stall = 5;
        assert!(sched::verify_schedule(&s, sm120()).is_err());
    }
}

#[test]
fn texture_register_dependencies_cover_each_operand() {
    let tex = |lod, shadow| Opc::Tex { dim: TexDim::D2, lod, shadow };
    for (opc, a, b) in [
        (tex(TexLod::Auto, false), 2, 1),
        (tex(TexLod::Zero, false), 2, 1),
        (tex(TexLod::Lod, false), 2, 2),
        (tex(TexLod::Zero, true), 2, 2),
        (Opc::Txd { dim: TexDim::D2 }, 4, 4),
    ] {
        let i = inst(opc, Some(0), Some(4), Src::Reg(8), None);
        assert_eq!(i.reg_def(), Some((0, 4)));
        assert_eq!(i.reg_uses(), [(4, a), (8, b)], "{opc:?}");
    }
}

#[test]
fn gfx_isa_encode_decode_roundtrip_all_new_opcodes() {
    let isa = sm120();
    let tex = |lod, shadow| Opc::Tex { dim: TexDim::D2, lod, shadow };
    // Each instruction, and the word the field table of `isa::sm120` gives it (no guard: PT in
    // bits 15:12; a register slot the form leaves out holds RZ).
    let cases: Vec<(PhysInst, u64, u64, &str)> = vec![
        (inst(Opc::Ald { offset: 0x80, comps: 4 }, Some(4), None, Src::Zero, None), 0x0000_80ff_ff04_7321, 0xc00, "ALD.4 R4, a[0x80]"),
        (inst(Opc::Ald { offset: 0x2f8, comps: 1 }, Some(9), None, Src::Zero, None), 0x0002_f8ff_ff09_7321, 0, "ALD.1 R9, a[0x2f8]"),
        (inst(Opc::Ast { offset: 0x70, comps: 4 }, None, None, Src::Reg(8), None), 0x0000_7008_ff00_7322, 0xcff, "AST.4 a[0x70], R8"),
        (inst(Opc::Ast { offset: 0x84, comps: 1 }, None, None, Src::Reg(3), None), 0x0000_8403_ff00_7322, 0xff, "AST.1 a[0x84], R3"),
        (inst(Opc::Ipa { offset: 0x7c, mode: IpaMode::Pass }, Some(2), None, Src::Zero, None), 0x0000_00ff_0002_7326, 0xe001f, "IPA.PASS R2, A[0X7C]"),
        (inst(Opc::Ipa { offset: 0x90, mode: IpaMode::Constant }, Some(5), None, Src::Zero, None), 0x0000_00ff_0005_7326, 0xe4024, "IPA.CONSTANT R5, A[0X90]"),
        (inst(tex(TexLod::Auto, false), Some(8), Some(2), Src::Reg(4), None), 0x20ff_ff04_0208_7d61, 0x081e_3f0a, "TEX.B.DXY R10, R8, R2, R4, 2D"),
        (inst(tex(TexLod::Zero, false), Some(8), Some(2), Src::Reg(4), None), 0x28ff_ff04_0208_7d61, 0x081e_0f0a, "TEX.B.LZ R10, R8, R2, R4, 2D"),
        (inst(tex(TexLod::Lod, false), Some(12), Some(2), Src::Reg(6), None), 0x28ff_ff06_020c_7d61, 0x089e_3f0e, "TEX.B.LL.DXY R14, R12, R2, R6, 2D"),
        (inst(tex(TexLod::Zero, true), Some(0), Some(4), Src::Reg(6), None), 0x28ff_ff06_0400_7d61, 0x081e_4f02, "TEX.B.LZ.DC R2, R0, R4, R6, 2D"),
        (inst(Opc::Txd { dim: TexDim::D2 }, Some(4), Some(8), Src::Reg(12), None), 0x20ff_ff0c_0804_7d6d, 0x081e_0f06, "TXD.B R6, R4, R8, R12, 2D"),
        (inst(Opc::Kill, None, None, Src::Zero, None), 0x795b, 0x0380_0000, "KILL"),
        (inst(Opc::FSwzAdd { ops: SWZ_DDX }, Some(3), Some(1), Src::Zero, Some(2)), 0x0000_0066_0103_7822, 0x2002, "FSWZADD.NDV R3, R1, R2, SubLeft/SubRight/SubLeft/SubRight"),
        (inst(Opc::FSwzAdd { ops: SWZ_DDY }, Some(3), Some(1), Src::Zero, Some(2)), 0x0000_005a_0103_7822, 0x2002, "FSWZADD.NDV R3, R1, R2, SubLeft/SubLeft/SubRight/SubRight"),
    ];
    let mut seen = std::collections::HashSet::new();
    for (i, lo, hi, listing) in &cases {
        let w = isa.encode_inst(i, 0, &[]).unwrap();
        assert_eq!((w.lo, w.hi & CTRL_FREE), (*lo, *hi), "{:?}: its word", i.opc);
        let d = decode(w, 0).unwrap();
        assert_eq!(d.inst, *i, "{:?}: decode of its own word", i.opc);
        let t = text(&d);
        assert!(t.starts_with(listing), "{:?}: listed as `{t}`", i.opc);
        seen.insert(std::mem::discriminant(&i.opc));
        // The classes the allocator, the scheduler and the dead-code pass go by.
        assert!(i.opc.is_stage_only(), "{:?} is a stage instruction", i.opc);
    }
    assert_eq!(seen.len(), 7, "ALD, AST, IPA, TEX, TXD, KILL and FSWZADD are all covered");

    // Every field value round-trips: sizes, addresses, modes, dimensions, levels, operators.
    let mut n = 0;
    let mut round = |i: PhysInst| {
        let w = isa.encode_inst(&i, 0x40, &[]).unwrap();
        assert_eq!(decode(w, 0x40).unwrap().inst, i);
        n += 1;
    };
    for offset in (0..0x400).step_by(4) {
        for comps in [1, 2, 4] {
            round(inst(Opc::Ald { offset, comps }, Some(8), None, Src::Zero, None));
            round(inst(Opc::Ast { offset, comps }, None, None, Src::Reg(8), None));
        }
        for mode in [IpaMode::Pass, IpaMode::Constant, IpaMode::State] {
            round(inst(Opc::Ipa { offset, mode }, Some(7), None, Src::Zero, None));
        }
    }
    for dim in [TexDim::D1, TexDim::D2, TexDim::D3, TexDim::Cube, TexDim::Array1D, TexDim::Array2D, TexDim::ArrayCube] {
        for lod in [TexLod::Auto, TexLod::Zero, TexLod::Bias, TexLod::Lod] {
            for shadow in [false, true] {
                round(inst(Opc::Tex { dim, lod, shadow }, Some(16), Some(4), Src::Reg(8), None));
            }
        }
        round(inst(Opc::Txd { dim }, Some(248), Some(4), Src::Reg(8), None));
    }
    let ops = [SwzOp::Add, SwzOp::SubLeft, SwzOp::SubRight, SwzOp::MoveLeft];
    for k in 0..256usize {
        round(inst(Opc::FSwzAdd { ops: [ops[k & 3], ops[k >> 2 & 3], ops[k >> 4 & 3], ops[k >> 6]] }, Some(1), Some(2), Src::Zero, Some(3)));
    }
    let mut guarded = inst(Opc::Kill, None, None, Src::Zero, None);
    guarded.guard = Some((2, true));
    round(guarded);
    // The quad shuffle a derivative reads its neighbour with: the clamp no longer fits 8 bits.
    round(inst(Opc::Shfl { mode: ShflMode::Bfly, lane: Some(2), clamp: SHFL_QUAD_CLAMP }, Some(1), Some(2), Src::Zero, None));
    assert_eq!(n, 256 * 9 + 7 * 9 + 256 + 2);

    // What the encoder refuses, and a word of a form the decoder does not know.
    for bad in [
        inst(Opc::Ald { offset: 0x82, comps: 1 }, Some(1), None, Src::Zero, None),
        inst(Opc::Ald { offset: 0x80, comps: 3 }, Some(1), None, Src::Zero, None),
        inst(Opc::Ast { offset: 0x400, comps: 1 }, None, None, Src::Reg(1), None),
        inst(Opc::Ast { offset: 0x80, comps: 1 }, None, None, Src::Imm(1), None),
        inst(tex(TexLod::Auto, false), Some(6), Some(2), Src::Reg(4), None),
        inst(Opc::Kill, Some(1), None, Src::Zero, None),
    ] {
        assert!(isa.encode_inst(&bad, 0, &[]).is_err(), "{bad:?} must be refused");
    }
    let ald = isa.encode_inst(&cases[0].0, 0, &[]).unwrap();
    for flip in [1u64 << 12, 1 << 13, 1 << 15] {
        // patch, physical and output attribute accesses: forms this compiler never writes
        assert!(decode(SassWord { lo: ald.lo, hi: ald.hi ^ flip }, 0).is_err(), "ALD with modifier bit {flip:#x}");
    }
}

#[test]
fn sph_vertex_and_pixel_golden_bytes() {
    // A vertex program reading attribute 0, lanes 1 and 2 of attribute 1 and the instance id,
    // writing its position and two generic lanes.
    let mut v = Sph::vertex();
    for addr in [0x80, 0x84, 0x88, 0x8c, 0x94, 0x98, 0x2f8] {
        v.mark_vertex_input(addr).unwrap();
    }
    for addr in [0x70, 0x74, 0x78, 0x7c, 0x80, 0x84] {
        v.mark_vertex_output(addr).unwrap();
    }
    let mut want = [0u32; 32];
    // type 1, version 4 << 5, shader type 1 << 10, SASS version 1 << 17
    want[0] = 1 | 4 << 5 | 1 << 10 | 1 << 17;
    // words 0x70 / 4 = 28 to 0x84 / 4 = 33 are stored: bits 147:140 and 159:152
    want[4] = 28 << 12 | 33 << 24;
    want[6] = 0b0110_1111; // generic inputs from bit 192
    want[10] = 1 << (350 - 320); // instance id: system inputs C, word 14
    want[13] = 0xf << (428 - 416) | 0b11 << (432 - 416); // position, then generic outputs
    assert_eq!(v.words, want);
    v.validate(Stage::Vertex).unwrap();
    assert!(v.validate(Stage::Fragment).is_err());
    assert_eq!(v.stage(), Some(Stage::Vertex));
    assert!(v.vertex_input(0x94) && !v.vertex_input(0x90) && v.vertex_input(0x2f8) && !v.vertex_input(0x2fc));
    assert!(v.vertex_output(0x7c) && v.vertex_output(0x84) && !v.vertex_output(0x88));
    let bytes = v.to_bytes();
    assert_eq!(bytes.len(), SPH_BYTES);
    assert_eq!(&bytes[..4], &[0x81, 0x04, 0x02, 0x00], "word 0, little-endian");
    assert_eq!(&bytes[16..20], &[0x00, 0xc0, 0x01, 0x21]);
    assert_eq!(Sph::from_bytes(&bytes), v);

    // A pixel program reading a perspective lane, a flat lane, a screen-linear lane and 1/w,
    // writing all of target 0 and two lanes of target 2, and killing.
    let mut p = Sph::pixel();
    p.mark_pixel_input(0x80, Interp::Perspective).unwrap();
    p.mark_pixel_input(0x84, Interp::Flat).unwrap();
    p.mark_pixel_input(0x90, Interp::ScreenLinear).unwrap();
    p.mark_pixel_input(0x7c, Interp::ScreenLinear).unwrap();
    for c in 0..4 {
        p.mark_target(0, c).unwrap();
    }
    p.mark_target(2, 0).unwrap();
    p.mark_target(2, 3).unwrap();
    let mut want = [0u32; 32];
    // type 2, version 4 << 5, shader type 5 << 10, MRT 1 << 14, SASS version 1 << 17
    want[0] = 2 | 4 << 5 | 5 << 10 | 1 << 14 | 1 << 17;
    want[4] = 0xff << 12; // nothing stored
    want[5] = 1 << (191 - 160); // 1/w: system inputs A/B
    want[6] = 2 | 1 << 2 | 3 << 8; // two bits a lane from bit 192
    want[18] = 0xf | 0b1001 << 8; // targets from bit 576
    assert_eq!(p.words, want);
    p.validate(Stage::Fragment).unwrap();
    assert!(!p.kills());
    p.set_kills();
    assert_eq!(p.words[0], want[0] | 1 << 15);
    assert_eq!(&p.to_bytes()[..4], &[0x82, 0xd4, 0x02, 0x00]);
    assert_eq!((p.pixel_input(0x80), p.pixel_input(0x84), p.pixel_input(0x90), p.pixel_input(0x88)), (Some(Interp::Perspective), Some(Interp::Flat), Some(Interp::ScreenLinear), None));
    assert!(p.pixel_reads_position(0x7c) && !p.pixel_reads_position(0x70));
    assert_eq!((p.target_mask(0), p.target_mask(1), p.target_mask(2)), (0xf, 0, 0b1001));

    // What the marks and the loader refuse.
    assert!(p.mark_pixel_input(0x80, Interp::Flat).is_err(), "one lane, two interpolation modes");
    assert!(p.mark_pixel_input(0x280, Interp::Flat).is_err() && p.mark_target(8, 0).is_err() && p.mark_target(0, 4).is_err());
    assert!(v.mark_vertex_input(0x70).is_err() && v.mark_vertex_output(0x2f8).is_err() && v.mark_vertex_output(0x82).is_err());
    for (word, bit, why) in [(0, 0, "type"), (0, 5, "version"), (0, 10, "shader type"), (0, 28, "stream-out"), (1, 3, "local memory"), (19, 1, "depth output")] {
        let mut bad = p.clone();
        bad.words[word] ^= 1 << bit;
        assert!(bad.validate(Stage::Fragment).is_err(), "a pixel header with a changed {why} must be refused");
    }
    let mut bad = v.clone();
    bad.words[4] = 40 << 12 | 33 << 24;
    assert!(bad.validate(Stage::Vertex).is_err(), "a store range that ends before it starts");
}

/// Run a straight-line arithmetic program with the given constant-bank words.
fn run_arithmetic(words: &[SassWord], constant: impl Fn(u16) -> u32) -> [u32; 256] {
    let mut r = [0u32; 256];
    let mut preds = [false; 8];
    let mut pc = 0;
    while let Some(word) = words.get(pc / 16) {
        let i = decode(*word, pc as u32).unwrap().inst;
        pc += 16;
        let pred = |p: Option<(u8, bool)>| p.is_none_or(|(p, neg)| (p == PT || preds[usize::from(p)]) != neg);
        if !pred(i.guard) { continue; }
        let b = match i.b {
            Src::Reg(x) => r[usize::from(x)],
            Src::Imm(v) => v,
            Src::Zero => 0,
        };
        let a = i.a.map_or(0.0, |reg| f32::from_bits(r[usize::from(reg)]));
        match i.opc {
            Opc::Mov => r[usize::from(i.d.unwrap())] = b,
            Opc::IAdd { neg_a, neg_b, wide: false } => {
                let x = a.to_bits();
                r[usize::from(i.d.unwrap())] = (if neg_a { x.wrapping_neg() } else { x })
                    .wrapping_add(if neg_b { b.wrapping_neg() } else { b });
            }
            Opc::Shf(ShfKind::RightU32) => r[usize::from(i.d.unwrap())] = r[usize::from(i.c.unwrap())].checked_shr(b).unwrap_or(0),
            Opc::Lop3 { lut: 0xc0 } => r[usize::from(i.d.unwrap())] = a.to_bits() & b,
            Opc::I2F { signed: false } => r[usize::from(i.d.unwrap())] = (b as f32).to_bits(),
            Opc::Mufu(MufuFn::Rcp) => r[usize::from(i.d.unwrap())] = f32::from_bits(b).recip().to_bits(),
            Opc::FFma { neg } => {
                let c = f32::from_bits(r[usize::from(i.c.unwrap_or(RZ))]);
                r[usize::from(i.d.unwrap())] = (if neg { -a } else { a }).mul_add(f32::from_bits(b), c).to_bits();
            }
            Opc::ISetp { cmp, signed: false, logic } => {
                let x = a.to_bits();
                let yes = match cmp {
                    ICmp::Eq => x == b, ICmp::Ne => x != b, ICmp::Lt => x < b,
                    ICmp::Le => x <= b, ICmp::Ge => x >= b, ICmp::Gt => x > b,
                };
                preds[usize::from(i.pd.unwrap())] = match logic {
                    PredLogic::And => yes && pred(i.ps), PredLogic::Or => yes || pred(i.ps), PredLogic::Xor => yes ^ pred(i.ps),
                };
            }
            Opc::Sel => r[usize::from(i.d.unwrap())] = if pred(i.ps) { a.to_bits() } else { b },
            Opc::Bra { target } => {
                assert!(target as usize >= pc, "unexpected loop in arithmetic shader");
                pc = target as usize;
            }
            Opc::Bssy { .. } | Opc::Bsync { .. } => {}
            Opc::Ldc { offset, wide: false } => r[usize::from(i.d.unwrap())] = constant(offset),
            Opc::FAdd { neg_a, neg_b, abs_a } => {
                let a = if abs_a { a.abs() } else { a };
                let b = f32::from_bits(b);
                r[usize::from(i.d.unwrap())] = ((if neg_a { -a } else { a }) + (if neg_b { -b } else { b })).to_bits();
            }
            Opc::FMul { rz: false } => r[usize::from(i.d.unwrap())] = (a * f32::from_bits(b)).to_bits(),
            Opc::FMnmx { max } => {
                let b = f32::from_bits(b);
                r[usize::from(i.d.unwrap())] = (if max { a.max(b) } else { a.min(b) }).to_bits();
            }
            Opc::Exit => break,
            Opc::Nop => {}
            o => panic!("unexpected instruction {o:?} in straight-line arithmetic"),
        }
    }
    r
}

#[test]
fn regalloc_reloads_uniforms_across_a_fragment_branch() {
    let mut m = MirFunc::default();
    let mut words = Vec::new();
    for k in 0..20u16 {
        let d = VRef { v: m.vreg(1), c: 0 };
        m.body.push(MNode::Inst(MInst { d: Some(d), ..MInst::new(Opc::Ldc { offset: k * 4, wide: false }) }));
        words.push(d);
    }
    let out = VRef { v: m.vreg(1), c: 0 };
    let arm = |reverse: bool| {
        let mut code = vec![MNode::Inst(MInst { d: Some(out), b: Src::Imm(u32::from(reverse)), ..MInst::new(Opc::Mov) })];
        for k in 1..words.len() {
            let rhs = words[if reverse { words.len() - k } else { k }];
            let add = MInst::new(Opc::IAdd { neg_a: false, neg_b: false, wide: false });
            code.push(MNode::Inst(MInst { d: Some(out), a: Some(out), b: Src::Reg(rhs), ..add }));
        }
        code
    };
    m.body.push(MNode::If { cond: words[0], then_: arm(false), else_: arm(true) });
    // Every value is read again after the join, so one load per arm would
    // leave all nineteen words live until the join.
    for &rhs in &words[1..] {
        let add = MInst::new(Opc::IAdd { neg_a: false, neg_b: false, wide: false });
        m.body.push(MNode::Inst(MInst { d: Some(out), a: Some(out), b: Src::Reg(rhs), ..add }));
    }
    let pins = [(out.v, 0)];
    let mut flat = regalloc::dce_pinned(opt::optimize(cf_reconv::flatten(m.clone()).unwrap()), &pins);
    opt::sink_ldc(&mut flat);
    assert!(regalloc::allocate_pinned(&flat, 8, 8, 2, &pins).is_err_and(|e| e.contains("register pressure")));
    for sched_mode in MODES {
        let opts = CompileOptions { max_regs: 8, sched_mode, ..Default::default() };
        let binary = compile_mir_pinned(m.clone(), &ComputeLayout::default(), opts, &pins).unwrap();
        assert!(binary.reg_count <= opts.max_regs);
        for cond in [0, 1] {
            let regs = run_arithmetic(&binary.words, |offset| if offset == 0 { cond } else { u32::from(offset) / 4 });
            assert_eq!(regs[0], 380 + (1 - cond));
        }
    }
}

#[test]
fn regalloc_pins_fragment_outputs_r0_r3() {
    // Twelve values that stay live to the end, then two output quads built from them: target
    // 1 first, so the order of definition is not the order of the registers.
    let build = || {
        let mut m = MirFunc::default();
        let mut vals = Vec::new();
        for k in 0..12u16 {
            let d = VRef { v: m.vreg(1), c: 0 };
            let mut ldc: MInst = Inst::new(Opc::Ldc { offset: 0x40 + 4 * k, wide: false });
            ldc.d = Some(d);
            m.body.push(MNode::Inst(ldc));
            let e = VRef { v: m.vreg(1), c: 0 };
            let mut add: MInst = Inst::new(Opc::IAdd { neg_a: false, neg_b: false, wide: false });
            (add.d, add.a, add.b) = (Some(e), Some(d), Src::Imm(u32::from(k) + 1));
            m.body.push(MNode::Inst(add));
            vals.push(e);
        }
        let (q1, q0) = (m.vreg(4), m.vreg(4));
        for (q, from) in [(q1, 4), (q0, 0)] {
            for c in 0..4u8 {
                let mut mov: MInst = Inst::new(Opc::Mov);
                (mov.d, mov.b) = (Some(VRef { v: q, c }), Src::Reg(vals[from + usize::from(c)]));
                m.body.push(MNode::Inst(mov));
            }
        }
        (m, q0, q1)
    };
    let value = |k: u32| 0x1000 + 0x40 + 4 * k + k + 1;
    for sched_mode in MODES {
        let (m, q0, q1) = build();
        let opts = CompileOptions { sched_mode, ..Default::default() };
        let s = compile_mir_pinned(m, &ComputeLayout::default(), opts, &[(q0, 0), (q1, 4)]).unwrap();
        let constant = |offset: u16| 0x1000 + u32::from(offset);
        let r = run_arithmetic(&s.words, constant);
        assert_eq!(r[..8], [0, 1, 2, 3, 4, 5, 6, 7].map(value), "{sched_mode:?}: target 0 in R0..R3, target 1 in R4..R7 at the exit");
        // Unpinned, the same function drops the quads: nothing reads them.
        let (m, ..) = build();
        let plain = compile_mir_pinned(m, &ComputeLayout::default(), opts, &[]).unwrap();
        assert!(plain.words.len() < s.words.len() || !opcodes(&plain.words).contains(&Opc::Mov));
        // Swapped pins move the values with them.
        let (m, q0, q1) = build();
        let swapped = compile_mir_pinned(m, &ComputeLayout::default(), opts, &[(q0, 4), (q1, 0)]).unwrap();
        assert_eq!(run_arithmetic(&swapped.words, constant)[..8], [4, 5, 6, 7, 0, 1, 2, 3].map(value), "{sched_mode:?}: the pins decide, not the allocation order");
    }

    // The allocator itself: a pin is where it was asked to be until the function ends, a pin
    // the verifier is told wrongly about is caught, and impossible pins are refused.
    let (m, q0, q1) = build();
    let pins = [(q0, 0u8), (q1, 4u8)];
    let flat = regalloc::dce_pinned(opt::optimize(cf_reconv::flatten(m).unwrap()), &pins);
    let end = flat.blocks.iter().map(|b| b.insts.len() as u32).sum::<u32>();
    let isa = sm120();
    let (phys, alloc) = regalloc::allocate_pinned(&flat, 128, isa.reg_alloc_granularity(), isa.reserved_top_regs(), &pins).unwrap();
    regalloc::verify_regalloc_pinned(&flat, &phys, &alloc, isa.reserved_top_regs(), &pins).unwrap();
    for (v, at) in pins {
        assert_eq!(alloc.base[v as usize], Some(at));
        assert_eq!(alloc.intervals[v as usize].map(|r| r.1), Some(end), "a pinned register is live to the end");
    }
    for (other, base) in alloc.base.iter().enumerate() {
        let (Some(base), Some((lo, hi))) = (base, alloc.intervals[other]) else { continue };
        for (v, at) in pins {
            let (plo, phi) = alloc.intervals[v as usize].unwrap();
            let shares = *base < at + 4 && at < *base + flat.vsize[other];
            assert!(other == v as usize || !shares || hi <= plo || phi < lo, "v{other} shares a pinned register while both are live");
        }
    }
    assert!(regalloc::verify_regalloc_pinned(&flat, &phys, &alloc, isa.reserved_top_regs(), &[(q0, 4), (q1, 0)]).is_err(), "the verifier checks the pins it is given");
    assert!(regalloc::allocate_pinned(&flat, 128, isa.reg_alloc_granularity(), isa.reserved_top_regs(), &[(q0, 0), (q1, 0)]).is_err(), "two pins on one register");
    assert!(regalloc::allocate_pinned(&flat, 128, isa.reg_alloc_granularity(), isa.reserved_top_regs(), &[(q0, 2)]).is_err(), "a quad off its alignment");
    assert!(regalloc::allocate_pinned(&flat, 128, isa.reg_alloc_granularity(), isa.reserved_top_regs(), &[(q0, 252)]).is_err(), "a pin past the usable registers");

    // No pins: the pinned entry points are the plain ones, on real kernels and both modes.
    for k in all_kernels().unwrap() {
        let (ir, entry, layout) = k.sass_inputs().unwrap();
        let mir = lower_ir(&ir, entry, &layout, SassArch::Sm120).unwrap();
        let flat = regalloc::dce(opt::optimize(cf_reconv::flatten(mir.clone()).unwrap()));
        let plain = regalloc::allocate(&flat, 128, isa.reg_alloc_granularity(), isa.reserved_top_regs()).unwrap();
        let pinned = regalloc::allocate_pinned(&flat, 128, isa.reg_alloc_granularity(), isa.reserved_top_regs(), &[]).unwrap();
        assert_eq!((plain.1.base, plain.1.reg_count), (pinned.1.base, pinned.1.reg_count), "{}", k.name);
        for sched_mode in MODES {
            let opts = CompileOptions { sched_mode, ..Default::default() };
            assert_eq!(k.sass(opts).unwrap().words, compile_mir_pinned(mir.clone(), &layout, opts, &[]).unwrap().words, "{} {sched_mode:?}", k.name);
        }
    }

    // A real fragment program: two targets, the second written first.
    let two = QUAD.replace("pixel: shader.fragment_output(0, vec4f)", "pixel: shader.fragment_output(0, vec4f)\n    aux: shader.fragment_output(1, vec4f)").replace("let uv = self.uv", "self.aux = vec4f(self.uv, self.gain, 1.0)\n        let uv = self.uv");
    for sched_mode in MODES {
        let draw = compile_splash_draw(&two, sched_mode).unwrap();
        assert_eq!((draw.fragment.sph.target_mask(0), draw.fragment.sph.target_mask(1), draw.fragment.sph.target_mask(2)), (0xf, 0xf, 0));
        // After the last write of each output register nothing else is written there.
        let insts: Vec<PhysInst> = draw.fragment.words.iter().enumerate().map(|(k, w)| decode(*w, 16 * k as u32).unwrap().inst).collect();
        let exit = insts.iter().position(|i| i.opc == Opc::Exit).unwrap();
        for out in 0..8u8 {
            let writes: Vec<usize> = (0..exit).filter(|&k| insts[k].d.is_some_and(|d| (d..d + insts[k].opc.widths().d).contains(&out))).collect();
            assert!(!writes.is_empty(), "{sched_mode:?}: R{out} is an output and is never written");
        }
        assert!(draw.fragment.reg_count >= 8 + sm120().reserved_top_regs());
    }
}

/// The float instructions of a lowered function in order, each with where its operands came
/// from: an earlier float instruction (`%n`), an immediate, or an input (`in`: a load, an
/// attribute, a uniform). Copies are followed; a perspective input's multiply by w is part
/// of reading it, so it counts as the input.
fn float_shape(m: &MirFunc) -> Vec<String> {
    fn walk<'a>(nodes: &'a [MNode], out: &mut Vec<&'a MInst>) {
        for n in nodes {
            match n {
                MNode::Inst(i) => out.push(i),
                MNode::If { then_, else_, .. } | MNode::IfCmp { then_, else_, .. } => {
                    walk(then_, out);
                    walk(else_, out);
                }
                MNode::Loop { body, cont } => {
                    walk(body, out);
                    walk(cont, out);
                }
                _ => {}
            }
        }
    }
    let mut insts = Vec::new();
    walk(&m.body, &mut insts);
    let mut label: HashMap<VRef, String> = HashMap::new();
    let mut raw = std::collections::HashSet::new();
    let mut shape = Vec::new();
    for i in insts {
        let name = |label: &HashMap<VRef, String>, r: VRef| label.get(&r).cloned().unwrap_or_else(|| "in".into());
        let b = match i.b {
            Src::Reg(r) => name(&label, r),
            Src::Imm(k) => format!("#{k:08x}"),
            Src::Zero => "#0".into(),
        };
        let Some(d) = i.d else { continue };
        let float = matches!(i.opc, Opc::FAdd { .. } | Opc::FMul { .. } | Opc::FFma { .. } | Opc::FMnmx { .. } | Opc::Mufu(_) | Opc::Frnd(_) | Opc::FSel | Opc::F2I { .. } | Opc::I2F { .. });
        let reads_raw = i.a.is_some_and(|a| raw.contains(&a)) || i.b.reg().is_some_and(|r| raw.contains(r));
        let lanes = (0..i.opc.widths().d).map(|c| VRef { v: d.v, c: d.c + c });
        if let Opc::Ipa { .. } = i.opc {
            raw.insert(d);
        } else if i.opc == Opc::Mov {
            label.insert(d, b);
        } else if reads_raw && matches!(i.opc, Opc::Mufu(MufuFn::Rcp) | Opc::FMul { rz: true }) {
            raw.insert(d);
        } else if float {
            let a = i.a.map_or("-".into(), |r| name(&label, r));
            let c = i.c.map_or("-".into(), |r| name(&label, r));
            label.insert(d, format!("%{}", shape.len()));
            shape.push(format!("{:?}({a}, {b}, {c})", i.opc));
        } else {
            for r in lanes {
                label.insert(r, "in".into());
            }
        }
    }
    shape
}

/// R1 (the compute-oracle proof). A stage body is lowered by the code that lowers a compute
/// kernel, so the PTX oracle that proves the kernels proves the bodies: here the fragment and
/// the vertex math of `QUAD`, written again as two compute kernels, lower to the same float
/// instructions with the same dataflow as the stage entries, as written and as precise math.
/// On an sm_120 device the two kernels then run against the PTX backend's, in both scheduling
/// modes: bit for bit as precise math, where every operation of both backends rounds once; as
/// written, where the PTX compiler may contract a multiply and an add wherever it likes and
/// this lowering contracts the scalar form alone, within the bound the compute suite holds
/// such kernels to.
#[test]
fn stage_body_as_compute_matches_ptx_oracle() {
    const KERNELS: &str = r#"{
        fragment_body: {
            workgroup_size: 64
            uvs: shader.buffer(vec2f)
            tints: shader.buffer(vec4f)
            out: shader.buffer_rw(vec4f)
            n: shader.uniform(u32)
            gain: shader.uniform(f32)
            main: fn() {
                let i = global_id().x
                if i < self.n {
                    let uv = self.uvs[i]
                    let tint = self.tints[i]
                    let gain = self.gain
                    let d = uv - vec2f(0.5, 0.5)
                    let r = sqrt(dot(d, d))
                    let k = clamp(1.0 - r * gain, 0.0, 1.0)
                    self.out[i] = tint * vec4f(k, k * k, exp(-r), 1.0) + vec4f(sin(uv.x * 6.0) * 0.125)
                }
            }
        }
        vertex_body: {
            workgroup_size: 64
            geoms: shader.buffer(vec2f)
            rects: shader.buffer(vec4f)
            out: shader.buffer_rw(vec4f)
            n: shader.uniform(u32)
            main: fn() {
                let i = global_id().x
                if i < self.n {
                    let geom = self.geoms[i]
                    let rect = self.rects[i]
                    let p = rect.xy + geom * rect.zw
                    self.out[i] = vec4f(p.x * 2.0 - 1.0, p.y * 2.0 - 1.0, 0.0, 1.0)
                }
            }
        }
    }"#;
    let kernels = compile_splash(KERNELS, &["fragment_body", "vertex_body"]).unwrap();
    let (ir, info) = splash_draw(QUAD).unwrap();
    let io = DrawIo::from_info(&info).unwrap();
    let math = |k: &SplashKernel, precise: bool| {
        let mut k = k.clone();
        k.ir.precise = precise;
        k
    };
    let prepared = |entry, precise: bool| {
        let mut m = ir.clone();
        m.precise = precise;
        makepad_script::makepad_shader::shader_ir_precise::lower_precise(&mut m, true);
        makepad_script::makepad_shader::shader_ir_inline::inline_entry(&mut m, entry, 262_144).unwrap();
        makepad_script::makepad_shader::shader_ir_compute::prune_const_ifs(&mut m, entry);
        m
    };
    for precise in [false, true] {
        for (kernel, entry, stage, least) in [("fragment_body", info.fragment, Stage::Fragment, 12), ("vertex_body", info.vertex, Stage::Vertex, 4)] {
            let k = math(kernel_named(&kernels, kernel), precise);
            let (kir, kentry, layout) = k.sass_inputs().unwrap();
            let as_compute = float_shape(&lower_ir(&kir, kentry, &layout, SassArch::Sm120).unwrap());
            let as_stage = float_shape(&lower::lower_stage(&prepared(entry, precise), entry, stage, &io, sm120()).unwrap().mir);
            assert!(as_compute.len() >= least, "{kernel}: {} float instructions is not the body", as_compute.len());
            assert_eq!(as_stage, as_compute, "{kernel} (precise {precise}): the {stage:?} stage lowers its body differently from the compute kernel");
            // The proof has teeth: another body is another shape.
            let other = float_shape(&lower::lower_stage(&prepared(info.vertex, precise), info.vertex, Stage::Vertex, &io, sm120()).unwrap().mir);
            assert!(stage == Stage::Vertex || other != as_compute);
        }
    }

    // Live: the two kernels against the PTX oracle on the device.
    let Some(cu) = cuda() else {
        assert!(std::env::var_os("NV_SASS_REQUIRE_DEVICE").is_none(), "NV_SASS_REQUIRE_DEVICE: no CUDA device");
        eprintln!("stage_body_as_compute_matches_ptx_oracle: no CUDA device, the live half did not run");
        return;
    };
    // A box with a GPU of another generation still runs this suite (the KVM gate does); only
    // a run that requires the device takes the wrong one as a hand-back.
    if cu.cc != (12, 0) {
        assert!(std::env::var_os("NV_SASS_REQUIRE_DEVICE").is_none(), "HAND BACK: the device ({}) is cc {}.{}, not sm_120", cu.name, cu.cc.0, cu.cc.1);
        eprintln!("stage_body_as_compute_matches_ptx_oracle: the device is cc {}.{}, not sm_120, the live half did not run", cu.cc.0, cu.cc.1);
        return;
    }
    let n = 1000usize;
    let floats = |seed: u32, len: usize, lo: f32, hi: f32| -> Vec<u8> {
        let mut x = seed;
        (0..len)
            .flat_map(|_| {
                x = x.wrapping_mul(1664525).wrapping_add(1013904223);
                (lo + (hi - lo) * ((x >> 8) as f32 / (1u32 << 24) as f32)).to_le_bytes()
            })
            .collect()
    };
    let cases: [(&str, Vec<(&str, Vec<u8>)>, Vec<(&str, u64)>); 2] = [
        ("fragment_body", vec![("uvs", floats(1, 2 * n, -0.25, 1.25)), ("tints", floats(2, 4 * n, 0.0, 1.0)), ("out", vec![0; 16 * n])], vec![("n", n as u64), ("gain", u64::from(1.75f32.to_bits()))]),
        ("vertex_body", vec![("geoms", floats(3, 2 * n, 0.0, 1.0)), ("rects", floats(4, 4 * n, -2.0, 2.0)), ("out", vec![0; 16 * n])], vec![("n", n as u64)]),
    ];
    for (precise, (name, bufs, scalars)) in [false, true].into_iter().flat_map(|p| cases.iter().map(move |c| (p, c))) {
        let k = math(kernel_named(&kernels, name), precise);
        // Precise math is the oracle's bits. As written, a lane may be an ulp or two from the
        // oracle's wherever only one of the two contracted a multiply and an add.
        let tol = if precise { 0.0 } else { 1e-6f32 };
        let name = format!("{name} ({})", if precise { "precise" } else { "as written" });
        let ptrs: Vec<u64> = bufs.iter().map(|(_, b)| cu.alloc(b.len()).unwrap()).collect();
        let mut values: Vec<(&str, u64)> = bufs.iter().zip(&ptrs).map(|((n, _), &p)| (*n, p)).collect();
        values.extend(scalars.iter().copied());
        let grid = [(n as u32).div_ceil(64), 1, 1];
        let run = |kernel: &common::cuda_ffi::Kernel, block: [u32; 3], shared: u32, params: &[u8]| {
            for ((_, init), &p) in bufs.iter().zip(&ptrs) {
                cu.upload(p, init).unwrap();
            }
            cu.launch(kernel, grid, block, shared, params).unwrap_or_else(|e| panic!("{name}: {e}"));
            let mut out = vec![0u8; 16 * n];
            cu.download(ptrs[2], &mut out).unwrap();
            out
        };
        let (ptx, ptx_layout) = k.ptx().unwrap();
        let pk = cu.load_ptx(&ptx, "kernel_main").unwrap();
        let want = run(&pk, ptx_layout.workgroup, ptx_layout.dynamic_shared_bytes, &pack_params(&ptx_layout, &values));
        cu.unload(pk);
        assert!(want.iter().any(|&b| b != 0), "{name}: the oracle wrote nothing");
        for sched_mode in MODES {
            let s = k.sass(CompileOptions { sched_mode, ..Default::default() }).unwrap();
            let sk = cu.load_cubin(&s.to_cubin().unwrap(), "kernel_main").unwrap_or_else(|e| panic!("{name} {sched_mode:?}: {e}"));
            let got = run(&sk, s.workgroup, s.dynamic_shared_bytes, &pack_params(&s.layout, &values));
            cu.unload(sk);
            // Per output lane: how many words differ from the oracle's, and by how much.
            let floats = |b: &[u8]| -> Vec<f32> { b.chunks_exact(4).map(|c| f32::from_le_bytes(c.try_into().unwrap())).collect() };
            let (w, g) = (floats(&want), floats(&got));
            let mut differ = [0usize; 4];
            let mut worst = [0f32; 4];
            for (at, (a, b)) in w.iter().zip(&g).enumerate().filter(|(_, (a, b))| a.to_bits() != b.to_bits()) {
                let d = (a - b).abs();
                differ[at % 4] += 1;
                worst[at % 4] = if d.is_nan() { f32::INFINITY } else { worst[at % 4].max(d) };
            }
            eprintln!("stage_body_as_compute_matches_ptx_oracle: {name} {sched_mode:?} on sm_120: words that differ from PTX by lane {differ:?} of {n} each, max abs {worst:?}");
            assert!(worst.iter().all(|&e| e <= tol), "{name} {sched_mode:?}: the SASS kernel and the PTX oracle differ by {worst:?} (lanes x, y, z, w; {differ:?} of {n} words), more than {tol:e}");
        }
        for p in ptrs {
            cu.free(p);
        }
    }
}

fn kernel_named<'a>(all: &'a [SplashKernel], name: &str) -> &'a SplashKernel {
    kernel(all, name)
}

#[test]
fn lower_discard_emits_kill_and_sets_sph_flag() {
    let killing = QUAD.replace("let uv = self.uv", "let uv = self.uv\n        if uv.x + uv.y > 1.5 { discard() }");
    for sched_mode in MODES {
        let draw = compile_splash_draw(&killing, sched_mode).unwrap();
        let ops = opcodes(&draw.fragment.words);
        assert_eq!(ops.iter().filter(|o| **o == Opc::Kill).count(), 1, "{sched_mode:?}: one KILL for the one discard");
        assert!(draw.fragment.kills && draw.fragment.sph.kills(), "{sched_mode:?}: the header says the program kills");
        // A discard does not end the program: the colour is still computed after it.
        let kill = ops.iter().position(|o| *o == Opc::Kill).unwrap();
        assert!(ops[kill..].iter().any(|o| matches!(o, Opc::Mufu(MufuFn::Sin))), "{sched_mode:?}: the body runs on after the KILL");
        assert!(!draw.vertex.kills && !draw.vertex.sph.kills() && !opcodes(&draw.vertex.words).contains(&Opc::Kill));
        draw.fragment.sph.validate(Stage::Fragment).unwrap();
        draw.vertex.sph.validate(Stage::Vertex).unwrap();

        // The same shader without the discard: no KILL, no flag, and otherwise the same header.
        let plain = compile_splash_draw(QUAD, sched_mode).unwrap();
        assert!(!plain.fragment.kills && !plain.fragment.sph.kills() && !opcodes(&plain.fragment.words).contains(&Opc::Kill));
        let mut flagged = plain.fragment.sph.clone();
        flagged.set_kills();
        assert_eq!(flagged, draw.fragment.sph);

        // What each stage declares is what its instructions touch.
        let (v, f) = (&plain.vertex, &plain.fragment);
        let vops = opcodes(&v.words);
        // geom (2 words) is attribute 0, the instance record (rect, tint: 8 words) attributes 1 and 2
        assert!(vops.contains(&Opc::Ald { offset: 0x90, comps: 4 }), "{sched_mode:?}: rect is read as one attribute: {vops:?}");
        assert!(vops.contains(&Opc::Ast { offset: 0x70, comps: 4 }), "{sched_mode:?}: the position is stored as one attribute");
        assert!((0..4).all(|c| v.sph.vertex_output(0x70 + 4 * c)) && v.sph.vertex_output(0x80) && v.sph.vertex_output(0x84));
        assert!(v.sph.vertex_input(0x80) && v.sph.vertex_input(0x84) && v.sph.vertex_input(0x90) && !v.sph.vertex_input(0x2f8));
        // uv: two perspective lanes; tint: four flat words after them
        assert_eq!((f.sph.pixel_input(0x80), f.sph.pixel_input(0x84)), (Some(Interp::Perspective), Some(Interp::Perspective)));
        assert!((0..4).all(|c| f.sph.pixel_input(0x90 + 4 * c) == Some(Interp::Flat)) && (0..4).all(|c| v.sph.vertex_output(0x90 + 4 * c)));
        assert!(f.sph.pixel_reads_position(0x7c), "a perspective lane needs 1/w");
        assert_eq!(f.sph.target_mask(0), 0xf);
        let fops = opcodes(&f.words);
        assert!(fops.contains(&Opc::Ipa { offset: 0x90, mode: IpaMode::Constant }) && fops.contains(&Opc::Ipa { offset: 0x80, mode: IpaMode::Pass }) && fops.contains(&Opc::FMul { rz: true }));
        assert!(fops.contains(&Opc::Ldc { offset: 0, wide: false }), "the uniform is bank 0, word 0");
    }

    // A discard is a fragment's: the vertex stage and compute kernels refuse it.
    let in_vertex = QUAD.replace("self.uv = self.geom", "self.uv = self.geom\n        if self.geom.x > 2.0 { discard() }");
    let (ir, info) = splash_draw(&in_vertex).unwrap();
    let e = compile_stage(&ir, info.vertex, Stage::Vertex, &DrawIo::from_info(&info).unwrap(), CompileOptions::default()).unwrap_err();
    assert!(e.contains("terminator"), "{e}");
    // A resource the stage compiler is not told the place of is refused, not zeroed.
    let (ir, info) = splash_draw(QUAD).unwrap();
    let mut io = DrawIo::from_info(&info).unwrap();
    io.cbuf0.clear();
    let e = compile_stage(&ir, info.fragment, Stage::Fragment, &io, CompileOptions::default()).unwrap_err();
    assert!(e.contains("unsupported SASS draw resource"), "{e}");
}

#[test]
fn sph_pixel_always_declares_position_w() {
    // Bit 191 (system inputs A/B, the position's W at 0x7c) is set before anything is marked:
    // the hardware traps on a pixel program whose header leaves it out.
    let fresh = Sph::pixel();
    assert_eq!(fresh.words[5], 1 << (191 - 160), "a pixel header that reads nothing still declares 1/w");
    assert!(fresh.pixel_reads_position(0x7c) && !fresh.pixel_reads_position(0x70) && !fresh.pixel_reads_position(0x78));
    fresh.validate(Stage::Fragment).unwrap();
    assert_eq!(Sph::vertex().words[5], 0, "the bit is the pixel header's alone");
    // A fragment stage with flat inputs only (nothing to divide by w) carries it too, and
    // marking the word again changes nothing.
    let flat = QUAD.replace("let uv = self.uv", "let uv = vec2f(0.25, 0.75)");
    for sched_mode in MODES {
        let draw = compile_splash_draw(&flat, sched_mode).unwrap();
        let f = &draw.fragment;
        assert!(!opcodes(&f.words).iter().any(|o| matches!(o, Opc::Ipa { mode: IpaMode::Pass, .. })), "{sched_mode:?}: no perspective lane is read");
        assert!(f.sph.pixel_reads_position(0x7c), "{sched_mode:?}: the header still declares 1/w");
        let mut again = f.sph.clone();
        again.mark_pixel_input(0x7c, Interp::ScreenLinear).unwrap();
        assert_eq!(again, f.sph);
    }
}

#[test]
fn stage_rejects_sparse_targets() {
    // Target k is read from R(4k)..: a program writing target 1 without target 0 would leave
    // the hardware four registers no output was put in.
    let (ir, info) = splash_draw(QUAD).unwrap();
    let dense = DrawIo::from_info(&info).unwrap();
    assert!(dense.fs_out.iter().all(|l| l.addr < 16) && dense.fs_out.len() == 4, "the shader writes target 0: {:?}", dense.fs_out);
    compile_stage(&ir, info.fragment, Stage::Fragment, &dense, CompileOptions::default()).unwrap();
    for target in [1u16, 2, 7] {
        let mut sparse = dense.clone();
        for lane in &mut sparse.fs_out {
            lane.addr += 16 * target;
        }
        let e = compile_stage(&ir, info.fragment, Stage::Fragment, &sparse, CompileOptions::default()).unwrap_err();
        assert!(e.contains("a gap"), "target {target} alone: {e}");
    }
    // Targets 0 and 1 together are dense; 0 and 2 are not.
    let mut two = Sph::pixel();
    two.mark_target(0, 0).unwrap();
    two.mark_target(1, 3).unwrap();
    assert!(two.targets_dense() && Sph::pixel().targets_dense());
    two.mark_target(3, 1).unwrap();
    assert!(!two.targets_dense());
}

#[test]
fn smoothstep_fragment_matches_host_f32() {
    let shader = r#"{
        vertex_pos: shader.vertex_position(vec4f)
        pixel: shader.fragment_output(0, vec4f)
        input: shader.uniform(f32)
        vertex: fn() { self.vertex_pos = vec4f(0.0, 0.0, 0.0, 1.0) }
        fragment: fn() {
            let a = smoothstep(0.0, 0.25, self.input)
            let b = smoothstep(-0.25, 0.75, self.input)
            self.pixel = vec4f(a, b, a, b)
        }
    }"#;
    let stage = compile_splash_draw(shader, SchedMode::DependencyGraph).unwrap().fragment;
    for x in [-1.0_f32, -0.25, 0.0, 0.0001234, 0.036, 0.125, 0.24999, 0.25, 0.625, 0.75, 1.0] {
        let expected = |lo: f32, hi: f32| {
            let t = ((x - lo) / (hi - lo)).clamp(0.0, 1.0);
            (t * t * (3.0 - 2.0 * t)).to_bits()
        };
        let regs = run_arithmetic(&stage.words, |offset| {
            assert_eq!(offset, 0, "the only uniform is the sample point");
            x.to_bits()
        });
        let (a, b) = (expected(0.0, 0.25), expected(-0.25, 0.75));
        assert_eq!(regs[..4], [a, b, a, b], "smoothstep at {x}");
    }
}

#[test]
fn unpack_colour_matches_host_division_for_every_byte() {
    use makepad_script::makepad_shader::shader_ir::{Builtin, ExprKind};
    let (mut ir, info) = splash_draw(r#"{
        vertex_pos: shader.vertex_position(vec4f)
        pixel: shader.fragment_output(0, vec4f)
        packed: shader.uniform(f32)
        vertex: fn() { self.vertex_pos = vec4f(0.0, 0.0, 0.0, 1.0) }
        fragment: fn() { self.pixel = unpack4u8(self.packed) }
    }"#).unwrap();
    let io = DrawIo::from_info(&info).unwrap();
    for builtin in [Builtin::Unpack4u8, Builtin::Unpack4x8Unorm] {
        let mut found = false;
        for func in &mut ir.functions {
            for e in &mut func.exprs {
                if let ExprKind::Builtin(op @ Builtin::Unpack4u8, _) = &mut e.kind {
                    *op = builtin;
                    found = true;
                }
            }
        }
        assert!(found, "shader contains the packed colour builtin");
        let draw = compile_draw(&ir, info.vertex, info.fragment, &io, CompileOptions::default()).unwrap();
        for n in 0u8..=255 {
            let bytes = [n, !n, n.wrapping_add(127), n.wrapping_add(1)];
            let word = u32::from_le_bytes(bytes);
            let regs = run_arithmetic(&draw.fragment.words, |offset| { assert_eq!(offset, 0); word });
            assert_eq!(regs[..4], bytes.map(|b| (f32::from(b) / 255.0).to_bits()), "{builtin:?}: {word:08x}");
        }
    }
}

#[test]
fn depth_clip_lowers_to_its_colour() {
    // MakepadOS has no XR depth picture: `depth_clip(world, colour, clip)` is its colour, as
    // on the Rust and the text backends. The colour reads every lane of `world`, so the two
    // fragment programs read the same inputs.
    let shader = |pixel: &str| {
        format!(
            r#"use mod.shader.depth_clip
            {{
                geom: shader.vertex_buffer(vec4f, nil)
                vertex_pos: shader.vertex_position(vec4f)
                pixel: shader.fragment_output(0, vec4f)
                world: shader.varying(vec4f)
                clip: shader.uniform(f32)
                vertex: fn() {{
                    self.world = self.geom
                    self.vertex_pos = self.geom
                }}
                fragment: fn() {{
                    let w = self.world
                    let c = w * 0.5 + vec4f(w.w, w.z, w.y, w.x)
                    self.pixel = {pixel}
                }}
            }}"#
        )
    };
    let clipped = compile_splash_draw(&shader("depth_clip(self.world, c, self.clip)"), SchedMode::DependencyGraph).unwrap();
    let plain = compile_splash_draw(&shader("c"), SchedMode::DependencyGraph).unwrap();
    assert_eq!(clipped.fragment.words, plain.fragment.words, "the fragment program is the colour's");
    assert_eq!(clipped.fragment.sph.to_bytes(), plain.fragment.sph.to_bytes(), "the same pixel header");
    assert_eq!(clipped.vertex.words, plain.vertex.words, "the vertex program does not change");
}

#[test]
fn video_texture_samples_like_a_level_zero_2d_read() {
    let video = r#"{
        geom: shader.vertex_buffer(vec2f, nil)
        vertex_pos: shader.vertex_position(vec4f)
        pixel: shader.fragment_output(0, vec4f)
        image: shader.texture_video()
        uv: shader.varying(vec2f)
        vertex: fn() {
            self.uv = self.geom
            self.vertex_pos = vec4f(self.geom.x, self.geom.y, 0.0, 1.0)
        }
        fragment: fn() { self.pixel = self.image.sample_video(self.uv) }
    }"#;
    let lod0 = video
        .replace("image: shader.texture_video()", "image: shader.texture_2d(float)")
        .replace("self.image.sample_video(self.uv)", "self.image.sample_lod(self.uv, 0.0)");
    let video = compile_splash_draw(video, SchedMode::DependencyGraph).unwrap();
    let lod0 = compile_splash_draw(&lod0, SchedMode::DependencyGraph).unwrap();
    let tex = Opc::Tex { dim: TexDim::D2, lod: TexLod::Zero, shadow: false };
    assert_eq!(opcodes(&video.fragment.words).iter().filter(|&&o| o == tex).count(), 1, "one level-0 TEX, no derivatives");
    assert_eq!(video, lod0);
}
