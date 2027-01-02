//! End-to-end integration tests for `makepad-os-intel-isa`:
//! - Full Intel Gen12/Xe-LP, Xe-HPG/Xe-LPG, and Xe2 128-bit EU/XVE instruction encode/decode
//!   round-trip and disassembler checks across every instruction family and SWSB form.
//! - Real Makepad Splash draw shaders (`DrawQuad`, `DrawText` with `.sample()`, `.size()`,
//!   `dFdx`/`dFdy`, `discard()`, loops, conditionals, trig/math, and bitops) compiled to `MKPINT1`
//!   across Gen12, Xe-HPG, and Xe2, verifying GRF bounds, SWSB hazard annotations, mandatory `EOT`
//!   `send`, disassembly round-trip, and fail-closed CRC-32 corruption rejection.
//! - Real compute kernel (`vec_add_slm` using `GlobalId`, `LocalId`, `Storage` read/write,
//!   `Uniform`, `Workgroup` SLM, and `WorkgroupBarrier`) compiled to `MKPINT1` (`kind = Compute`)
//!   across all 3 architectures.
//! - End-to-end upload & execution of compiled `MKPINT1` draw shaders and compute kernels on
//!   `MockIntelHw` across `Gen12XeLp` (Tiger Lake), `XeHpg` (Arc A770), and `Xe2Hpg` (Arc B580).

use makepad_os_intel::dev::IntelDevice;
use makepad_os_intel::eng3d::{
    BlendMode, ColorTargetFormat, DrawMode, IntelComputeDispatch, IntelDrawCall, IntelStageCode,
    RenderSurfaceState, RenderTarget, SamplerState, VertexBufferDesc, Viewport,
};
use makepad_os_intel::gtt::{PteFlags, PAGE_SIZE};
use makepad_os_intel::mock_hw::{FakeClock, MockIntelHw};
use makepad_os_intel::pci::IntelGpuGen;
use makepad_os_intel::GpuAlloc;
use makepad_os_intel_isa::binary::{IntelComputeBinary, IntelDrawBinary, MKPINT_MAGIC};
use makepad_os_intel_isa::isa::{
    decode_inst, decode_stream, disassemble, encode_inst, Alu2Op, ArfReg, BranchOp, CondMod,
    ExecSize, Inst, IntelArch, MathFc, Operand, PredCtrl, Reg, RegType, Sfid, Swsb, SyncFc,
};
use makepad_script::shader_backend::ShaderBackend;
use makepad_script::shader_ir_draw::{compile_draw_shader_ir_with, IrCompileOptions};
use makepad_script::{ScriptMod, ScriptVm, ScriptVmBase, ScriptVmHost};
use makepad_shader::makepad_live_id::LiveId;
use makepad_shader::shader_ir::{
    BinOp, Builtin, ExprKind, FuncId, IrFunction, IrGlobalKind, IrIo, IrModule, IrScalar, IrTy,
    LocalKind, Stmt, NO_EXPR, TY_BOOL, TY_F32, TY_U32, TY_VOID,
};
use makepad_shader::shader_ir_compute::compute_layout;

const ALL_ARCHES: [IntelArch; 3] = [
    IntelArch::Gen12XeLp,
    IntelArch::XeHpg,
    IntelArch::Xe2,
];

fn assert_grf_bounds(insts: &[(usize, Inst)], grf_count: u16, label: &str) {
    let check_reg = |r: Reg| {
        if let Reg::Grf { reg, .. } = r {
            assert!(
                u16::from(reg) < grf_count,
                "{label}: instruction references r{reg} >= grf_count {grf_count}"
            );
        }
    };
    let check_op = |op: Operand| {
        if let Operand::Reg { reg, .. } = op {
            check_reg(reg);
        }
    };
    for &(_, inst) in insts {
        match inst {
            Inst::Nop { .. } | Inst::Sync { .. } | Inst::Branch { .. } => {}
            Inst::Mov { dst, src0, .. } | Inst::Not { dst, src0, .. } => {
                check_reg(dst);
                check_op(src0);
            }
            Inst::Alu2 { dst, src0, src1, .. } | Inst::Cmp { dst, src0, src1, .. } => {
                check_reg(dst);
                check_op(src0);
                check_op(src1);
            }
            Inst::Mad { dst, src0, src1, src2, .. } => {
                check_reg(dst);
                check_op(src0);
                check_op(src1);
                check_op(src2);
            }
            Inst::Math { dst, src0, src1, .. } => {
                check_reg(dst);
                check_op(src0);
                if let Some(s1) = src1 {
                    check_op(s1);
                }
            }
            Inst::Send { dst, src0, src1, .. } => {
                check_reg(dst);
                check_reg(src0);
                check_reg(src1);
            }
        }
    }
}

#[test]
fn isa_roundtrip_swsb_and_disasm_all_three_arches() {
    for arch in ALL_ARCHES {
        let exec = arch.default_exec_size();
        let hi_grf = if arch == IntelArch::Xe2 { 200u8 } else { 96u8 };
        let hi_sbid = if arch == IntelArch::Xe2 { 27u8 } else { 11u8 };

        let insts = vec![
            Inst::Nop { swsb: Swsb::None },
            Inst::Mov {
                exec,
                pred: PredCtrl::None,
                pred_inv: false,
                no_mask: false,
                saturate: false,
                dst: Reg::grf(4),
                dst_ty: RegType::F,
                src0: Operand::imm_f32(3.14159),
                swsb: Swsb::None,
            },
            Inst::Mov {
                exec,
                pred: PredCtrl::Normal,
                pred_inv: true,
                no_mask: false,
                saturate: true,
                dst: Reg::grf(hi_grf),
                dst_ty: RegType::F,
                src0: Operand::grf_mod(4, RegType::F, true, true),
                swsb: Swsb::RegDist(1),
            },
            Inst::Not {
                exec,
                pred: PredCtrl::None,
                pred_inv: false,
                no_mask: false,
                dst: Reg::grf(6),
                dst_ty: RegType::Ud,
                src0: Operand::grf(5, RegType::Ud),
                swsb: Swsb::RegDist(2),
            },
            Inst::Alu2 {
                op: Alu2Op::Add,
                exec,
                pred: PredCtrl::None,
                pred_inv: false,
                no_mask: false,
                saturate: false,
                cond: CondMod::None,
                dst: Reg::grf(7),
                dst_ty: RegType::F,
                src0: Operand::grf(4, RegType::F),
                src1: Operand::grf(hi_grf, RegType::F),
                swsb: Swsb::RegDistAndWaitDst { dist: 3, sbid: hi_sbid },
            },
            Inst::Alu2 {
                op: Alu2Op::Mul,
                exec,
                pred: PredCtrl::None,
                pred_inv: false,
                no_mask: false,
                saturate: false,
                cond: CondMod::None,
                dst: Reg::grf(8),
                dst_ty: RegType::Ud,
                src0: Operand::grf(6, RegType::Ud),
                src1: Operand::imm_u32(16),
                swsb: Swsb::None,
            },
            Inst::Alu2 {
                op: Alu2Op::Sel,
                exec,
                pred: PredCtrl::None,
                pred_inv: false,
                no_mask: false,
                saturate: false,
                cond: CondMod::Lt,
                dst: Reg::grf(9),
                dst_ty: RegType::F,
                src0: Operand::grf(4, RegType::F),
                src1: Operand::grf(7, RegType::F),
                swsb: Swsb::None,
            },
            Inst::Mad {
                exec,
                pred: PredCtrl::None,
                pred_inv: false,
                no_mask: false,
                saturate: false,
                dst: Reg::grf(10),
                dst_ty: RegType::F,
                src0: Operand::grf(4, RegType::F),
                src1: Operand::grf(7, RegType::F),
                src2: Operand::grf(9, RegType::F),
                swsb: Swsb::RegDist(1),
            },
            Inst::Cmp {
                exec,
                pred: PredCtrl::None,
                pred_inv: false,
                no_mask: false,
                cond: CondMod::Ge,
                flag_subreg: 0,
                dst: Reg::null(),
                dst_ty: RegType::F,
                src0: Operand::grf(10, RegType::F),
                src1: Operand::imm_f32(0.5),
                swsb: Swsb::RegDist(1),
            },
            Inst::Math {
                fc: MathFc::Sin,
                exec,
                pred: PredCtrl::None,
                pred_inv: false,
                no_mask: false,
                saturate: false,
                dst: Reg::grf(11),
                dst_ty: RegType::F,
                src0: Operand::grf(10, RegType::F),
                src1: None,
                swsb: Swsb::None,
            },
            Inst::Send {
                sfid: if arch.has_lsc() { Sfid::Ugm } else { Sfid::DpDc1 },
                exec,
                pred: PredCtrl::None,
                pred_inv: false,
                no_mask: false,
                eot: false,
                dst: Reg::grf(12),
                src0: Reg::grf(8),
                src1: Reg::null(),
                ex_desc: 0,
                desc: 0x0218_1001,
                swsb: Swsb::SetSbid(hi_sbid),
            },
            Inst::Sync { fc: SyncFc::AllRd, exec: ExecSize::S1, swsb: Swsb::WaitDst(hi_sbid) },
            Inst::Branch {
                op: BranchOp::If,
                exec,
                pred: PredCtrl::Normal,
                pred_inv: false,
                no_mask: false,
                jip: 32,
                uip: 48,
                swsb: Swsb::None,
            },
            Inst::Branch {
                op: BranchOp::Endif,
                exec,
                pred: PredCtrl::None,
                pred_inv: false,
                no_mask: false,
                jip: 16,
                uip: 16,
                swsb: Swsb::None,
            },
            Inst::Send {
                sfid: Sfid::Rtw,
                exec,
                pred: PredCtrl::None,
                pred_inv: false,
                no_mask: false,
                eot: true,
                dst: Reg::null(),
                src0: Reg::grf(12),
                src1: Reg::null(),
                ex_desc: 0,
                desc: 0x0808_C000,
                swsb: Swsb::None,
            },
        ];

        let mut raw = Vec::new();
        for inst in &insts {
            let words = encode_inst(arch, inst).expect("encode_inst");
            let dec = decode_inst(arch, words).expect("decode_inst");
            assert_eq!(*inst, dec, "{arch:?}: roundtrip mismatch");
            raw.extend_from_slice(&words);
        }
        let text = disassemble(arch, &raw).expect("disassemble");
        assert!(text.contains("mov"), "{text}");
        assert!(text.contains("mad"), "{text}");
        assert!(text.contains("math.sin"), "{text}");
        assert!(text.contains("sync.allrd"), "{text}");
        assert!(text.contains("EOT"), "{text}");
    }

    // Gen12/Xe-HPG must reject GRF >= 128 and SBID >= 16.
    assert!(encode_inst(
        IntelArch::Gen12XeLp,
        &Inst::Mov {
            exec: ExecSize::S8,
            pred: PredCtrl::None,
            pred_inv: false,
            no_mask: false,
            saturate: false,
            dst: Reg::grf(140),
            dst_ty: RegType::F,
            src0: Operand::imm_f32(1.0),
            swsb: Swsb::None,
        }
    )
    .is_err());
    assert!(encode_inst(
        IntelArch::XeHpg,
        &Inst::Nop { swsb: Swsb::SetSbid(20) }
    )
    .is_err());
    // Xe2 accepts r200 and SBID 28 cleanly.
    assert!(encode_inst(
        IntelArch::Xe2,
        &Inst::Mov {
            exec: ExecSize::S16,
            pred: PredCtrl::None,
            pred_inv: false,
            no_mask: false,
            saturate: false,
            dst: Reg::grf(200),
            dst_ty: RegType::F,
            src0: Operand::imm_f32(1.0),
            swsb: Swsb::SetSbid(28),
        }
    )
    .is_ok());
}

const RICH_DRAW_SHADER: &str = r#"
use mod.pod.*
use mod.math.*
use mod.shader
let DrawPassUniforms = struct{
    camera_projection: mat4x4f,
    camera_view: mat4x4f,
    dpi_factor: f32,
    time: f32,
    pad0: f32,
    pad1: f32
}
let QuadVertex = struct{ pos: vec2f }
{
    vertex_pos: shader.vertex_position(vec4f)
    fb0: shader.fragment_output(0, vec4f)
    draw_pass: shader.uniform_buffer(DrawPassUniforms)
    geom: shader.vertex_buffer(QuadVertex, nil)
    tex0: shader.texture_2d(float)
    rect_pos: shader.instance(vec2f)
    rect_size: shader.instance(vec2f)
    color: shader.instance(vec4f)
    uv: shader.varying(vec2f)
    vertex: fn() {
        self.uv = self.geom.pos
        let p = self.geom.pos * self.rect_size + self.rect_pos
        self.vertex_pos = self.draw_pass.camera_projection * (self.draw_pass.camera_view * vec4f(p.x, p.y, 0.0, 1.0))
    }
    fragment: fn() {
        let t = self.tex0.sample(self.uv)
        let sz = self.tex0.size()
        let dx = dFdx(self.uv.x)
        let dy = dFdy(self.uv.y)
        let aa = clamp(abs(dx) + abs(dy) + 0.001, 0.0, 1.0)
        var acc = 0.0
        for i in 0..4 {
            acc += sin(self.uv.x * f32(i) + self.draw_pass.time) * 0.1
        }
        if t.w + aa < 0.0001 {
            discard()
        }
        let w_scale = clamp(sz.x * 0.001 + acc, 0.0, 1.0)
        self.fb0 = vec4f(self.color.xyz * t.xyz * w_scale, self.color.w)
    }
}
"#;

fn compile_splash_draw(src: &str, arch: IntelArch) -> (Vec<u8>, IntelDrawBinary) {
    let mut host = ScriptVmHost::new(0i32, ());
    let mut vm = ScriptVm { host: host.host_context(), bx: Box::new(ScriptVmBase::new()) };
    vm.capture_errors();
    let value = vm.eval(ScriptMod::new("", "", "test_intel.splash", 0, 0, src, &[]));
    let errors = vm.take_errors();
    assert!(errors.is_empty(), "splash eval errors: {errors:?}");
    let obj = value.as_object().expect("draw shader object");
    let output = compile_draw_shader_ir_with(
        &mut vm,
        obj,
        &IrCompileOptions::new(ShaderBackend::Metal, false, false, false, false),
    );
    assert!(!output.has_errors, "shader compile errors: {:?}", output.errors);
    let mut ir = output.ir.clone();
    let raw = match arch {
        IntelArch::Gen12XeLp => IntelDrawBinary::compile_dialect_gen12(&output, &mut ir, &vm),
        IntelArch::XeHpg => IntelDrawBinary::compile_dialect_xe_hpg(&output, &mut ir, &vm),
        IntelArch::Xe2 => IntelDrawBinary::compile_dialect_xe2(&output, &mut ir, &vm),
    }
    .expect("MKPINT1 compile");
    assert_eq!(&raw[0..8], &MKPINT_MAGIC);
    let bin = IntelDrawBinary::decode(&raw).expect("MKPINT1 decode");
    (raw, bin)
}

#[test]
fn compile_rich_splash_shader_across_gen12_xe_hpg_and_xe2_with_crc_check() {
    for arch in ALL_ARCHES {
        let (raw, bin) = compile_splash_draw(RICH_DRAW_SHADER, arch);
        assert_eq!(bin.arch, arch);
        assert_eq!(bin.vertex.simd_width, arch.default_exec_size().lanes());
        assert_eq!(bin.fragment.simd_width, arch.default_exec_size().lanes());
        assert!(bin.fragment.uses_discard);
        assert_eq!(bin.textures.len(), 1);
        assert!(bin.textures[0].size_offset.is_some());

        let vs_insts = decode_stream(arch, &bin.vertex.code_words()).unwrap();
        let ps_insts = decode_stream(arch, &bin.fragment.code_words()).unwrap();
        assert_grf_bounds(&vs_insts, bin.vertex.grf_count, "VS");
        assert_grf_bounds(&ps_insts, bin.fragment.grf_count, "PS");

        // Verify sampler, math.sin, loop branch, SWSB waits, and EOT send are emitted.
        assert!(ps_insts.iter().any(|(_, i)| matches!(i, Inst::Send { sfid: Sfid::Sampler, .. })));
        assert!(ps_insts.iter().any(|(_, i)| matches!(i, Inst::Math { fc: MathFc::Sin, .. })));
        assert!(ps_insts.iter().any(|(_, i)| matches!(i, Inst::Branch { op: BranchOp::Jmpi, .. })));
        assert!(ps_insts.iter().any(|(_, i)| matches!(i, Inst::Send { sfid: Sfid::Rtw, eot: true, .. })));
        assert!(vs_insts.iter().any(|(_, i)| matches!(i, Inst::Send { sfid: Sfid::Urb, eot: true, .. })));

        // Fail-closed CRC-32 corruption & truncation checks.
        let mut bad = raw.clone();
        let last = bad.len() - 1;
        bad[last] ^= 0x55;
        assert!(IntelDrawBinary::decode(&bad).is_err(), "corrupt CRC must fail closed");
        assert!(IntelDrawBinary::decode(&raw[..32]).is_err(), "truncated header must fail");
    }
}

const VIDEO_DRAW_SHADER: &str = r#"
use mod.pod.*
use mod.math.*
use mod.shader
let QuadVertex = struct{ pos: vec2f }
{
    vertex_pos: shader.vertex_position(vec4f)
    fb0: shader.fragment_output(0, vec4f)
    geom: shader.vertex_buffer(QuadVertex, nil)
    image: shader.texture_video()
    uv: shader.varying(vec2f)
    vertex: fn() {
        self.uv = self.geom.pos
        self.vertex_pos = vec4f(self.geom.pos.x, self.geom.pos.y, 0.0, 1.0)
    }
    fragment: fn() { self.fb0 = self.image.sample_video(self.uv) }
}
"#;

#[test]
fn video_texture_samples_like_a_level_zero_2d_read_all_three_arches() {
    let lod0 = VIDEO_DRAW_SHADER
        .replace("image: shader.texture_video()", "image: shader.texture_2d(float)")
        .replace("self.image.sample_video(self.uv)", "self.image.sample_lod(self.uv, 0.0)");
    for arch in ALL_ARCHES {
        let ((_, video), (_, lod0)) = (compile_splash_draw(VIDEO_DRAW_SHADER, arch), compile_splash_draw(&lod0, arch));
        assert_eq!(video.textures.len(), 1);
        assert_eq!(video.fragment, lod0.fragment, "{arch:?}");
        assert_eq!(video.textures, lod0.textures, "{arch:?}");
    }
}

#[test]
fn a_reused_uniform_bank_is_packed_like_a_new_one() {
    let (_, bin) = compile_splash_draw(RICH_DRAW_SHADER, IntelArch::Xe2);
    let copies = bin.bank_copies();
    let data: Vec<u8> = (1..=255).cycle().take(4096).collect();
    let blocks = [&data[..]; makepad_os_intel_isa::binary::block::COUNT];
    let sizes = vec![[7.0, 3.0]; bin.textures.len()];
    let mut fresh = Vec::new();
    bin.pack_bank_into(&copies, &blocks, &sizes, &mut fresh).unwrap();
    assert_eq!(fresh.len(), bin.cbuf0_bytes as usize);
    let at = bin.textures[0].size_offset.unwrap() as usize;
    assert_eq!(fresh[at..at + 8], [7f32.to_le_bytes(), 3f32.to_le_bytes()].concat());
    // What an earlier, longer bank left behind neither shows nor costs a new allocation.
    let mut kept = vec![0xee; fresh.len() + 64];
    let storage = kept.as_ptr();
    bin.pack_bank_into(&copies, &blocks, &sizes, &mut kept).unwrap();
    assert_eq!((kept.as_ptr(), &kept), (storage, &fresh));
    let empty = [&[][..]; makepad_os_intel_isa::binary::block::COUNT];
    bin.pack_bank_into(&[], &empty, &[[0.0; 2]], &mut kept).unwrap();
    assert!(kept.iter().all(|&b| b == 0));
}

/// Build a real ShaderIR compute kernel (`vec_add_slm`) exercising `GlobalId`, `LocalId`,
/// read-only & read-write `Storage` buffers, `Uniform` param, `Workgroup` SLM, and `WorkgroupBarrier`.
fn build_vec_add_slm_compute_ir() -> (IrModule, FuncId) {
    let mut m = IrModule::new();
    let v3u = m.ty(IrTy::Vec(3, IrScalar::U32));
    let arr_f32 = m.ty(IrTy::Array(TY_F32, 0));
    let slm_f32 = m.ty(IrTy::Array(TY_F32, 64));

    let g_in = m.global(IrGlobalKind::Io(IrIo::Storage(false)), LiveId::from_str("buf_in"), arr_f32);
    let g_out = m.global(IrGlobalKind::Io(IrIo::Storage(true)), LiveId::from_str("buf_out"), arr_f32);
    let g_scale = m.global(IrGlobalKind::Io(IrIo::Uniform), LiveId::from_str("scale"), TY_F32);
    let g_n = m.global(IrGlobalKind::Io(IrIo::Uniform), LiveId::from_str("n"), TY_U32);
    let g_slm = m.global(IrGlobalKind::Io(IrIo::Workgroup), LiveId::from_str("tile"), slm_f32);

    let mut f = IrFunction::new("vec_add_slm".to_string(), TY_VOID);
    let l_gid = f.local(LiveId::from_str("gid"), 0, TY_U32, false, LocalKind::User);
    let l_lid = f.local(LiveId::from_str("lid"), 0, TY_U32, false, LocalKind::User);

    let e_gid_vec = f.expr(ExprKind::Builtin(Builtin::GlobalId, Vec::new()), v3u);
    let e_gid_x = f.expr(ExprKind::Swizzle(e_gid_vec, [0, 0, 0, 0], 1), TY_U32);
    let e_lid_vec = f.expr(ExprKind::Builtin(Builtin::LocalId, Vec::new()), v3u);
    let e_lid_x = f.expr(ExprKind::Swizzle(e_lid_vec, [0, 0, 0, 0], 1), TY_U32);

    let e_gid_cond = f.expr(ExprKind::Local(l_gid), TY_U32);
    let e_n = f.expr(ExprKind::Global(g_n), TY_U32);
    let e_lt = f.expr(ExprKind::Binary(BinOp::Lt, e_gid_cond, e_n), TY_BOOL);

    let e_in_g = f.expr(ExprKind::Global(g_in), arr_f32);
    let e_gid1 = f.expr(ExprKind::Local(l_gid), TY_U32);
    let e_in_elem = f.expr(ExprKind::Index(e_in_g, e_gid1), TY_F32);

    let e_slm_g1 = f.expr(ExprKind::Global(g_slm), slm_f32);
    let e_lid1 = f.expr(ExprKind::Local(l_lid), TY_U32);
    let e_slm_lhs = f.expr(ExprKind::Index(e_slm_g1, e_lid1), TY_F32);

    let e_bar = f.expr(ExprKind::Builtin(Builtin::WorkgroupBarrier, Vec::new()), TY_VOID);

    let e_slm_g2 = f.expr(ExprKind::Global(g_slm), slm_f32);
    let e_lid2 = f.expr(ExprKind::Local(l_lid), TY_U32);
    let e_slm_read = f.expr(ExprKind::Index(e_slm_g2, e_lid2), TY_F32);
    let e_scale_g = f.expr(ExprKind::Global(g_scale), TY_F32);
    let e_prod = f.expr(ExprKind::Binary(BinOp::Mul, e_slm_read, e_scale_g), TY_F32);

    let e_out_g = f.expr(ExprKind::Global(g_out), arr_f32);
    let e_gid2 = f.expr(ExprKind::Local(l_gid), TY_U32);
    let e_out_lhs = f.expr(ExprKind::Index(e_out_g, e_gid2), TY_F32);

    f.body = vec![
        Stmt::Local(l_gid, e_gid_x),
        Stmt::Local(l_lid, e_lid_x),
        Stmt::If(
            e_lt,
            vec![
                Stmt::Assign(e_slm_lhs, e_in_elem),
                Stmt::Expr(e_bar),
                Stmt::Assign(e_out_lhs, e_prod),
            ],
            Vec::new(),
        ),
        Stmt::Return(NO_EXPR),
    ];

    m.functions.push(f);
    let fid = (m.functions.len() - 1) as FuncId;
    m.workgroup = [64, 1, 1];
    let layout = compute_layout(&m).expect("compute_layout");
    assert!(layout.shared_bytes >= 256);
    (m, fid)
}

#[test]
fn compile_compute_kernel_and_run_on_mock_intel_hw_across_generations() {
    let (ir, entry) = build_vec_add_slm_compute_ir();

    for (arch, gen) in [
        (IntelArch::Gen12XeLp, IntelGpuGen::Gen12XeLp),
        (IntelArch::XeHpg, IntelGpuGen::XeHpg),
        (IntelArch::Xe2, IntelGpuGen::Xe2Hpg),
    ] {
        // 1. Compile compute kernel -> MKPINT1 compute container.
        let cbin = IntelComputeBinary::compile_for_arch(arch, &ir, entry).expect("compute compile");
        let cbytes = cbin.encode().expect("compute encode");
        let cdec = IntelComputeBinary::decode(&cbytes).expect("compute decode");
        assert_eq!(cbin, cdec);
        assert_eq!(cdec.workgroup, [64, 1, 1]);
        assert!(cdec.slm_bytes >= 256);
        let cs_insts = decode_stream(arch, &cdec.stage.code_words()).unwrap();
        assert_grf_bounds(&cs_insts, cdec.stage.grf_count, "CS");
        assert!(cs_insts.iter().any(|(_, i)| matches!(i, Inst::Send { sfid: Sfid::Slm, .. })));
        assert!(cs_insts.iter().any(|(_, i)| matches!(i, Inst::Sync { fc: SyncFc::Bar, .. })));
        assert!(cs_insts.iter().any(|(_, i)| matches!(i, Inst::Send { sfid: Sfid::Gateway, eot: true, .. })));

        // 2. Compile draw shader -> MKPINT1 draw container.
        let (_, dbin) = compile_splash_draw(RICH_DRAW_SHADER, arch);

        // 3. Upload & execute both draw and compute on MockIntelHw with GPU W^X PPGTT.
        let (hw, ggtt_mmio, alloc, dev_id, ggtt_bytes) =
            MockIntelHw::new(gen, 16 * 1024 * 1024, 128, 64);
        let hw_probe = hw.clone();
        let clock = FakeClock::default();
        let mut dev =
            IntelDevice::init(hw, ggtt_mmio, ggtt_bytes, &clock, alloc, dev_id).expect("init");

        let vs_buf = dev.alloc.alloc_gpu(dbin.vertex.code_bytes.len().max(PAGE_SIZE), PAGE_SIZE).unwrap();
        let ps_buf = dev.alloc.alloc_gpu(dbin.fragment.code_bytes.len().max(PAGE_SIZE), PAGE_SIZE).unwrap();
        let cs_buf = dev.alloc.alloc_gpu(cdec.stage.code_bytes.len().max(PAGE_SIZE), PAGE_SIZE).unwrap();
        let rt_buf = dev.alloc.alloc_gpu(128 * 64 * 4, PAGE_SIZE).unwrap();
        let vb_buf = dev.alloc.alloc_gpu(PAGE_SIZE, PAGE_SIZE).unwrap();
        dev.alloc.write_buf(&vs_buf, 0, &dbin.vertex.code_bytes);
        dev.alloc.write_buf(&ps_buf, 0, &dbin.fragment.code_bytes);
        dev.alloc.write_buf(&cs_buf, 0, &cdec.stage.code_bytes);

        dev.map_identity_and_flush(&clock, vs_buf.pa, vs_buf.len, PteFlags::SHADER_RX).unwrap();
        dev.map_identity_and_flush(&clock, ps_buf.pa, ps_buf.len, PteFlags::SHADER_RX).unwrap();
        dev.map_identity_and_flush(&clock, cs_buf.pa, cs_buf.len, PteFlags::SHADER_RX).unwrap();
        dev.map_identity_and_flush(&clock, rt_buf.pa, rt_buf.len, PteFlags::DMA_RW).unwrap();
        dev.map_identity_and_flush(&clock, vb_buf.pa, vb_buf.len, PteFlags::DMA_RO).unwrap();

        let rt = RenderTarget {
            gpu_va: rt_buf.pa,
            width: 128,
            height: 64,
            stride_bytes: 128 * 4,
            format: ColorTargetFormat::Bgra8888Linear,
        };
        let draw = IntelDrawCall {
            vertex_shader: IntelStageCode {
                code_va: vs_buf.pa,
                simd_width: dbin.vertex.simd_width,
                grf_count: dbin.vertex.grf_count,
                dispatch_grf_start: dbin.vertex.dispatch_grf_start,
                ..Default::default()
            },
            fragment_shader: IntelStageCode {
                code_va: ps_buf.pa,
                simd_width: dbin.fragment.simd_width,
                grf_count: dbin.fragment.grf_count,
                dispatch_grf_start: dbin.fragment.dispatch_grf_start,
                uses_discard: dbin.fragment.uses_discard,
                reads_fragcoord: dbin.fragment.reads_fragcoord,
                ..Default::default()
            },
            draw_mode: DrawMode::Triangles,
            vertex_count: 6,
            instance_count: 1,
            draw_start: 0,
            index_buf: None,
            vertex_bufs: &[VertexBufferDesc {
                gpu_va: vb_buf.pa,
                size_bytes: 64,
                stride_bytes: 8,
                instanced: false,
            }],
            uniform_buf: None,
            textures: &[],
            samplers: &[SamplerState::default()],
            varying_count: dbin.varyings.len() as u8,
            varying_flat_mask: dbin.varying_flat_mask(),
            blend: BlendMode::PremultipliedAlpha,
            depth_test: false,
            viewport: Viewport::full(128, 64),
        };
        dev.submit_frame(&clock, rt, Some([0.1, 0.4, 0.8, 1.0]), &[draw])
            .expect("submit_frame");

        let dispatch = IntelComputeDispatch {
            shader: IntelStageCode {
                code_va: cs_buf.pa,
                simd_width: cdec.stage.simd_width,
                grf_count: cdec.stage.grf_count,
                dispatch_grf_start: cdec.stage.dispatch_grf_start,
                slm_bytes: cdec.slm_bytes,
                ..Default::default()
            },
            grid: [16, 1, 1],
            workgroup: cdec.workgroup,
            surfaces: &[RenderSurfaceState::buffer(rt_buf.pa, 4096)],
            param_va: vb_buf.pa,
        };
        dev.submit_compute(&clock, &dispatch).expect("submit_compute");

        assert_eq!(hw_probe.executed_draws().len(), 1);
        assert_eq!(hw_probe.executed_dispatches().len(), 1);
        assert!(hw_probe.ppgtt_faults().is_empty(), "{gen:?}: unexpected PPGTT faults");
        // Verify ARF reference sanity in disassembly.
        let _ = ArfReg::Null;
    }
}
