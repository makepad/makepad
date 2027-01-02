//! End-to-end integration tests for `makepad-os-amd-isa`:
//! - Full AMD GCN5 (`GFX9`), RDNA2 (`GFX10.3`), and RDNA3 (`GFX11`) instruction encode/decode
//!   round-trip and disassembler checks across all instruction families.
//! - Real Makepad Splash draw shaders (`DrawQuad`, `DrawColor`, `DrawText` with `.sample()`,
//!   `.size()`, `dFdx`/`dFdy`, `discard()`, `DsoStroke`, and loops/bit-ops) compiled to
//!   `MKPAMD1` across all 3 architectures, verifying VGPR bounds, `S_WAITCNT` hazard waits,
//!   `RSRC1`/`RSRC2`, disassembly round-trip, and CRC-32 corruption rejection.
//! - Real compute kernel (`vec_add_lds` using `GlobalId`, `LocalId`, `Storage` read/write,
//!   `Uniform`, `Workgroup` LDS shared memory, and `Barrier`) compiled to `MKPAMD1` (`kind = Compute`)
//!   across all 3 architectures.
//! - End-to-end upload & execution of compiled `MKPAMD1` draw shaders and compute kernels on
//!   `MockAmdHw` for `GFX9` (Vega Renoir APU), `GFX10.3` (RDNA2 Rembrandt APU), and `GFX11`
//!   (RDNA3 Phoenix APU).

use makepad_os_amd::dev::AmdDevice;
use makepad_os_amd::eng3d::{
    AmdComputeDispatch, AmdDrawCall, AmdStageCode, BlendMode, ColorTargetFormat, DrawMode,
    IndexType, RenderTarget, SqBufRsrc, SqImgRsrc, SqImgSamp, TexFormat, Viewport,
};
use makepad_os_amd::mmu::{VmFlags, PAGE_SIZE};
use makepad_os_amd::mock_hw::{FakeClock, MockAmdHw};
use makepad_os_amd::pci::AmdGpuFamily;
use makepad_os_amd::GpuAlloc;
use makepad_os_amd_isa::binary::{AmdComputeBinary, AmdDrawBinary, MKPAMD_MAGIC};
use makepad_os_amd_isa::isa::{
    decode_stream, disassemble, encode_inst, pack_waitcnt, AmdArch, DsOp, ExpTarget, GlobalOp,
    InlineF32, Inst, MimgOp, MubufOp, SmemOp, Sop1Op, Sop2Op, SopcOp, SopkOp, SoppOp, Src,
    VinterpOp, Vop1Op, Vop2Op, Vop3Op, VopcOp,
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

const ALL_ARCHES: [AmdArch; 3] = [
    AmdArch::Gfx9Vega,
    AmdArch::Gfx10_3Rdna2,
    AmdArch::Gfx11Rdna3,
];

/// Assert every VGPR index referenced by any decoded instruction is strictly `< vgpr_count`.
fn assert_vgpr_bounds(insts: &[(usize, Inst)], vgpr_count: u16, label: &str) {
    let check_v = |v: u8| {
        assert!(
            u16::from(v) < vgpr_count,
            "{label}: instruction references v{v} >= vgpr_count {vgpr_count}"
        );
    };
    let check_src = |s: Src| match s {
        Src::Vgpr(v) | Src::Dpp16(v, _) => check_v(v),
        _ => {}
    };
    for &(_, inst) in insts {
        match inst {
            Inst::Vop1 { vdst, src0, .. } => {
                check_v(vdst);
                check_src(src0);
            }
            Inst::Vop2 { vdst, src0, vsrc1, .. } => {
                check_v(vdst);
                check_src(src0);
                check_v(vsrc1);
            }
            Inst::Vop3 { vdst, src0, src1, src2, .. } => {
                check_v(vdst);
                check_src(src0);
                check_src(src1);
                check_src(src2);
            }
            Inst::Vopc { src0, vsrc1, .. } => {
                check_src(src0);
                check_v(vsrc1);
            }
            Inst::Mubuf { op, vdata, vaddr, .. } => {
                check_v(vaddr);
                let lanes = match op {
                    MubufOp::BufferLoadDwordX4 | MubufOp::BufferStoreDwordX4 => 4,
                    MubufOp::BufferLoadDwordX2 => 2,
                    _ => 1,
                };
                for i in 0..lanes {
                    check_v(vdata + i);
                }
            }
            Inst::Global { vdst_or_data, vaddr, .. } => {
                check_v(vdst_or_data);
                check_v(vaddr);
            }
            Inst::Mimg { vdata, vaddr, dmask, .. } => {
                check_v(vaddr);
                let n = dmask.count_ones().max(1) as u8;
                for i in 0..n {
                    check_v(vdata + i);
                }
            }
            Inst::Vinterp { vdst, vsrc, .. } => {
                check_v(vdst);
                check_v(vsrc);
            }
            Inst::Exp { en, vsrc, .. } => {
                for (i, &v) in vsrc.iter().enumerate() {
                    if (en & (1 << i)) != 0 {
                        check_v(v);
                    }
                }
            }
            Inst::Ds { op, vdst, vaddr, vdata0, .. } => {
                check_v(vaddr);
                match op {
                    DsOp::ReadB32 => check_v(vdst),
                    DsOp::WriteB32 => check_v(vdata0),
                }
            }
            Inst::Sop1 { .. }
            | Inst::Sop2 { .. }
            | Inst::Sopc { .. }
            | Inst::Sopk { .. }
            | Inst::Sopp { .. }
            | Inst::Smem { .. } => {}
        }
    }
}

#[test]
fn isa_roundtrip_and_disasm_all_three_arches() {
    for arch in ALL_ARCHES {
        let wave_sop1 = if arch == AmdArch::Gfx9Vega {
            (Sop1Op::AndSaveExecB64, Sop1Op::WqmB64)
        } else {
            (Sop1Op::AndSaveExecB32, Sop1Op::WqmB32)
        };
        let insts = vec![
            Inst::Vop1 { op: Vop1Op::MovB32, vdst: 3, src0: Src::InlineFloat(InlineF32::One) },
            Inst::Vop1 { op: Vop1Op::MovB32, vdst: 4, src0: Src::Literal(0x4049_0FDB) },
            Inst::Vop1 { op: Vop1Op::MovB32, vdst: 21, src0: Src::Dpp16(3, 0xB1) },
            Inst::Vop1 { op: Vop1Op::RcpF32, vdst: 5, src0: Src::Vgpr(3) },
            Inst::Vop1 { op: Vop1Op::RsqF32, vdst: 6, src0: Src::Vgpr(4) },
            Inst::Vop1 { op: Vop1Op::SqrtF32, vdst: 7, src0: Src::Vgpr(5) },
            Inst::Vop1 { op: Vop1Op::ExpF32, vdst: 8, src0: Src::Vgpr(6) },
            Inst::Vop1 { op: Vop1Op::LogF32, vdst: 9, src0: Src::Vgpr(7) },
            Inst::Vop1 { op: Vop1Op::SinF32, vdst: 10, src0: Src::Vgpr(8) },
            Inst::Vop1 { op: Vop1Op::CosF32, vdst: 11, src0: Src::Vgpr(9) },
            Inst::Vop1 { op: Vop1Op::FloorF32, vdst: 12, src0: Src::Vgpr(10) },
            Inst::Vop1 { op: Vop1Op::FractF32, vdst: 13, src0: Src::Vgpr(11) },
            Inst::Vop1 { op: Vop1Op::CvtF32I32, vdst: 14, src0: Src::Vgpr(12) },
            Inst::Vop1 { op: Vop1Op::CvtF32U32, vdst: 15, src0: Src::Vgpr(13) },
            Inst::Vop1 { op: Vop1Op::CvtI32F32, vdst: 16, src0: Src::Vgpr(14) },
            Inst::Vop1 { op: Vop1Op::CvtU32F32, vdst: 17, src0: Src::Vgpr(15) },
            Inst::Vop1 { op: Vop1Op::TruncF32, vdst: 18, src0: Src::Vgpr(16) },
            Inst::Vop1 { op: Vop1Op::RndneF32, vdst: 19, src0: Src::Vgpr(17) },
            Inst::Vop1 { op: Vop1Op::NotB32, vdst: 20, src0: Src::Vgpr(18) },
            Inst::Vop2 { op: Vop2Op::CndmaskB32, vdst: 20, src0: Src::Vgpr(3), vsrc1: 4 },
            Inst::Vop2 { op: Vop2Op::AddF32, vdst: 5, src0: Src::Vgpr(3), vsrc1: 4 },
            Inst::Vop2 { op: Vop2Op::SubF32, vdst: 6, src0: Src::Vgpr(5), vsrc1: 3 },
            Inst::Vop2 { op: Vop2Op::MulF32, vdst: 7, src0: Src::Sgpr(4), vsrc1: 6 },
            Inst::Vop2 { op: Vop2Op::MinF32, vdst: 8, src0: Src::Vgpr(7), vsrc1: 5 },
            Inst::Vop2 { op: Vop2Op::MaxF32, vdst: 9, src0: Src::Vgpr(8), vsrc1: 6 },
            Inst::Vop2 { op: Vop2Op::AndB32, vdst: 10, src0: Src::InlineInt(15), vsrc1: 9 },
            Inst::Vop2 { op: Vop2Op::OrB32, vdst: 11, src0: Src::Vgpr(10), vsrc1: 9 },
            Inst::Vop2 { op: Vop2Op::XorB32, vdst: 12, src0: Src::Vgpr(11), vsrc1: 10 },
            Inst::Vop2 { op: Vop2Op::AddU32, vdst: 13, src0: Src::Vgpr(12), vsrc1: 11 },
            Inst::Vop2 { op: Vop2Op::SubU32, vdst: 14, src0: Src::Vgpr(13), vsrc1: 12 },
            Inst::Vop2 { op: Vop2Op::LshlrevB32, vdst: 15, src0: Src::InlineInt(2), vsrc1: 14 },
            Inst::Vop2 { op: Vop2Op::LshrrevB32, vdst: 16, src0: Src::InlineInt(4), vsrc1: 15 },
            Inst::Vop2 { op: Vop2Op::AshrrevI32, vdst: 17, src0: Src::InlineInt(1), vsrc1: 16 },
            Inst::Vop3 {
                op: Vop3Op::FmaF32,
                vdst: 18,
                src0: Src::Vgpr(3),
                src1: Src::Vgpr(4),
                src2: Src::Vgpr(5),
                abs: 0b001,
                neg: 0b010,
                clamp: true,
            },
            Inst::Vop3 {
                op: Vop3Op::MulLoU32,
                vdst: 19,
                src0: Src::Vgpr(10),
                src1: Src::InlineInt(16),
                src2: Src::InlineInt(0),
                abs: 0,
                neg: 0,
                clamp: false,
            },
            Inst::Vop3 {
                op: Vop3Op::BfeU32,
                vdst: 21,
                src0: Src::Vgpr(10),
                src1: Src::InlineInt(8),
                src2: Src::InlineInt(8),
                abs: 0,
                neg: 0,
                clamp: false,
            },
            Inst::Vopc { op: VopcOp::CmpLtF32, src0: Src::Vgpr(3), vsrc1: 4 },
            Inst::Vopc { op: VopcOp::CmpEqU32, src0: Src::InlineInt(0), vsrc1: 10 },
            Inst::Sop1 { op: Sop1Op::MovB32, sdst: 8, ssrc0: Src::Literal(0xDEAD_BEEF) },
            Inst::Sop1 { op: wave_sop1.0, sdst: 2, ssrc0: Src::VccLo },
            Inst::Sop1 { op: wave_sop1.1, sdst: 126, ssrc0: Src::ExecLo },
            Inst::Sop2 { op: Sop2Op::AddU32, sdst: 10, ssrc0: Src::Sgpr(8), ssrc1: Src::InlineInt(4) },
            Inst::Sopc { op: SopcOp::CmpEqU32, ssrc0: Src::Sgpr(10), ssrc1: Src::InlineInt(0) },
            Inst::Sopk { op: SopkOp::MovkI32, sdst: 11, imm16: -42 },
            Inst::Smem { op: SmemOp::LoadDwordX4, sdata: 4, sbase: 0, offset: 0 },
            Inst::Smem { op: SmemOp::LoadDwordX8, sdata: 16, sbase: 0, offset: 48 },
            Inst::Mubuf {
                op: MubufOp::BufferLoadDwordX4,
                vdata: 2,
                vaddr: 0,
                srsrc: 8,
                soffset: 128,
                offset: 16,
                idxen: false,
                offen: true,
                glc: false,
            },
            Inst::Global { op: GlobalOp::LoadDword, vdst_or_data: 6, vaddr: 2, saddr: 16, offset: 8 },
            Inst::Global { op: GlobalOp::StoreDword, vdst_or_data: 6, vaddr: 2, saddr: 16, offset: 12 },
            Inst::Mimg { op: MimgOp::ImageSample, vdata: 6, vaddr: 2, srsrc: 16, ssamp: 24, dmask: 0xF },
            Inst::Vinterp { op: VinterpOp::P1F32, vdst: 7, vsrc: 0, attr: 1, attr_chan: 0, vsrc2: 0 },
            Inst::Vinterp { op: VinterpOp::P2F32, vdst: 7, vsrc: 1, attr: 1, attr_chan: 0, vsrc2: 0 },
            Inst::Vinterp { op: VinterpOp::MovF32, vdst: 8, vsrc: 0, attr: 2, attr_chan: 3, vsrc2: 0 },
            Inst::Ds { op: DsOp::WriteB32, vdst: 0, vaddr: 2, vdata0: 6, offset: 0 },
            Inst::Ds { op: DsOp::ReadB32, vdst: 7, vaddr: 2, vdata0: 0, offset: 0 },
            Inst::Exp { target: ExpTarget::Pos(0), en: 0xF, vsrc: [2, 3, 4, 5], done: true, vm: false, compr: false },
            Inst::Exp { target: ExpTarget::Param(0), en: 0x3, vsrc: [6, 7, 0, 0], done: false, vm: false, compr: false },
            Inst::Exp { target: ExpTarget::Mrt(0), en: 0xF, vsrc: [6, 7, 8, 9], done: true, vm: true, compr: false },
            Inst::Sopp { op: SoppOp::Waitcnt, simm16: pack_waitcnt(arch, 0, 7, 0) },
            Inst::Sopp { op: SoppOp::Barrier, simm16: 0 },
            Inst::Sopp { op: SoppOp::CbranchScc0, simm16: 2 },
            Inst::Sopp { op: SoppOp::Nop, simm16: 0 },
            Inst::Sopp { op: SoppOp::Endpgm, simm16: 0 },
        ];

        let mut words = Vec::new();
        for inst in &insts {
            encode_inst(arch, inst, &mut words);
        }

        let decoded = decode_stream(arch, &words)
            .unwrap_or_else(|e| panic!("{arch:?} decode_stream failed: {e}"));
        assert_eq!(
            decoded.len(),
            insts.len(),
            "{arch:?} instruction count mismatch: decoded {} vs expected {}",
            decoded.len(),
            insts.len()
        );
        for (idx, (want, (_, got))) in insts.iter().zip(&decoded).enumerate() {
            assert_eq!(
                got, want,
                "{arch:?} instruction #{idx} round-trip mismatch:\n  want: {want:?}\n  got:  {got:?}"
            );
        }
        let full_disasm = disassemble(arch, &words).expect("disassemble");
        assert!(full_disasm.contains("s_endpgm"));
        assert!(full_disasm.contains("s_waitcnt"));
    }
}

fn compile_splash_draw(arch: AmdArch, name: &str, source: &str) -> (AmdDrawBinary, Vec<u8>) {
    let mut host = ScriptVmHost::new(0i32, ());
    let mut vm = ScriptVm { host: host.host_context(), bx: Box::new(ScriptVmBase::new()) };
    vm.capture_errors();
    let value = vm.eval(ScriptMod::new("", "", name, 0, 0, source, &[]));
    let errors = vm.take_errors();
    assert!(errors.is_empty(), "{name}: splash eval errors: {errors:?}");
    let obj = value.as_object().expect("shader object");
    let output = compile_draw_shader_ir_with(
        &mut vm,
        obj,
        &IrCompileOptions::new(ShaderBackend::Metal, false, false, false, false),
    );
    assert!(!output.has_errors, "{name}: shader compile errors: {:?}", output.errors);
    let mut ir = output.ir.clone();
    let raw = AmdDrawBinary::compile_dialect_for_arch(arch, &output, &mut ir, &vm)
        .unwrap_or_else(|e| panic!("{name} ({arch:?}) compile failed: {e}"));
    assert_eq!(&raw[0..8], &MKPAMD_MAGIC);
    let bin = AmdDrawBinary::decode(&raw)
        .unwrap_or_else(|e| panic!("{name} ({arch:?}) MKPAMD1 decode failed: {e}"));
    assert_eq!(bin.arch, arch);
    assert_eq!(bin.encode().expect("re-encode"), raw);

    // CRC-32 corruption rejection: flipping any payload bit must fail decode.
    let mut corrupt = raw.clone();
    let mid = corrupt.len() - 5;
    corrupt[mid] ^= 0x40;
    assert!(
        AmdDrawBinary::decode(&corrupt).is_err(),
        "{name} ({arch:?}): CRC-32 failed to reject corrupted MKPAMD1"
    );

    // Disassemble and verify VS and PS streams + VGPR bounds + S_ENDPGM terminator.
    let vs_insts = decode_stream(arch, &bin.vertex.code_words())
        .unwrap_or_else(|e| panic!("{name} ({arch:?}) VS decode failed: {e}"));
    let ps_insts = decode_stream(arch, &bin.fragment.code_words())
        .unwrap_or_else(|e| panic!("{name} ({arch:?}) PS decode failed: {e}"));
    assert!(
        matches!(vs_insts.last(), Some((_, Inst::Sopp { op: SoppOp::Endpgm, .. }))),
        "{name} ({arch:?}) VS must end with s_endpgm"
    );
    assert!(
        matches!(ps_insts.last(), Some((_, Inst::Sopp { op: SoppOp::Endpgm, .. }))),
        "{name} ({arch:?}) PS must end with s_endpgm"
    );
    assert_vgpr_bounds(&vs_insts, bin.vertex.vgpr_count, &format!("{name} VS {arch:?}"));
    assert_vgpr_bounds(&ps_insts, bin.fragment.vgpr_count, &format!("{name} PS {arch:?}"));
    assert!(
        vs_insts.iter().any(|(_, i)| matches!(i, Inst::Exp { target: ExpTarget::Pos(0), .. })),
        "{name} ({arch:?}) VS must export POS0"
    );
    assert!(
        ps_insts.iter().any(|(_, i)| matches!(i, Inst::Exp { target: ExpTarget::Mrt(0), .. })),
        "{name} ({arch:?}) PS must export MRT0"
    );
    (bin, raw)
}

const SHADER_DRAW_QUAD: &str = r#"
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
        self.fb0 = vec4f(self.color.xyz * self.color.w, self.color.w)
    }
}
"#;

const SHADER_DRAW_COLOR: &str = r#"
use mod.pod.*
use mod.math.*
use mod.shader
let QuadVertex = struct{ pos: vec2f }
{
    vertex_pos: shader.vertex_position(vec4f)
    fb0: shader.fragment_output(0, vec4f)
    geom: shader.vertex_buffer(QuadVertex, nil)
    rect_pos: shader.instance(vec2f)
    rect_size: shader.instance(vec2f)
    color: shader.uniform(vec4f)
    pos: shader.varying(vec2f)
    vertex: fn() {
        self.pos = self.geom.pos
        let p = self.geom.pos * self.rect_size + self.rect_pos
        self.vertex_pos = vec4f(p.x, p.y, 0.0, 1.0)
    }
    fragment: fn() {
        let edge = clamp(min(self.pos.x, 1.0 - self.pos.x) * 4.0, 0.0, 1.0)
        self.fb0 = vec4f(self.color.xyz * edge, self.color.w)
    }
}
"#;

const SHADER_DRAW_TEXT: &str = r#"
use mod.pod.*
use mod.math.*
use mod.shader
let QuadVertex = struct{ pos: vec2f }
{
    vertex_pos: shader.vertex_position(vec4f)
    fb0: shader.fragment_output(0, vec4f)
    frag_coord: shader.fragment_position(vec4f)
    geom: shader.vertex_buffer(QuadVertex, nil)
    atlas: shader.texture_2d(float)
    rect_pos: shader.instance(vec2f)
    rect_size: shader.instance(vec2f)
    uv_min: shader.instance(vec2f)
    uv_max: shader.instance(vec2f)
    color: shader.instance(vec4f)
    uv: shader.varying(vec2f)
    vertex: fn() {
        self.uv = mix(self.uv_min, self.uv_max, self.geom.pos)
        let p = self.geom.pos * self.rect_size + self.rect_pos
        self.vertex_pos = vec4f(p.x, p.y, 0.0, 1.0)
    }
    fragment: fn() {
        let tex_sz = self.atlas.size()
        let sample = self.atlas.sample(self.uv)
        let dx = dFdx(self.uv.x * tex_sz.x)
        let dy = dFdy(self.uv.y * tex_sz.y)
        let fw = max(abs(dx) + abs(dy), 0.001)
        let alpha = clamp((sample.x - 0.5) / fw + 0.5, 0.0, 1.0)
        if alpha < 0.01 {
            discard()
        }
        let fade = clamp(self.frag_coord.x * 0.001 + 0.5, 0.0, 1.0)
        self.fb0 = vec4f(self.color.xyz * alpha * fade, alpha * self.color.w)
    }
}
"#;

const SHADER_DSO_STROKE: &str = r#"
use mod.pod.*
use mod.math.*
use mod.shader
let StrokeVertex = struct{ pos: vec2f }
{
    vertex_pos: shader.vertex_position(vec4f)
    fb0: shader.fragment_output(0, vec4f)
    geom: shader.vertex_buffer(StrokeVertex, nil)
    p0: shader.instance(vec2f)
    p1: shader.instance(vec2f)
    width: shader.instance(f32)
    color: shader.instance(vec4f)
    local: shader.varying(vec2f)
    len: shader.varying(f32)
    vertex: fn() {
        let d = self.p1 - self.p0
        let l = max(sqrt(d.x * d.x + d.y * d.y), 0.0001)
        let dir = d / l
        let nrm = vec2f(-dir.y, dir.x)
        let p = self.p0 + dir * (self.geom.pos.x * l) + nrm * ((self.geom.pos.y - 0.5) * self.width)
        self.local = vec2f(self.geom.pos.x * l, (self.geom.pos.y - 0.5) * self.width)
        self.len = l
        self.vertex_pos = vec4f(p.x, p.y, 0.0, 1.0)
    }
    fragment: fn() {
        let dist = abs(self.local.y)
        let glow = exp(-dist * dist * 2.0) * (0.75 + 0.25 * sin(self.local.x * 3.14159))
        self.fb0 = vec4f(self.color.xyz * glow, self.color.w * clamp(glow, 0.0, 1.0))
    }
}
"#;

const SHADER_LOOP_AND_BITS: &str = r#"
use mod.pod.*
use mod.math.*
use mod.shader
let QuadVertex = struct{ pos: vec2f }
{
    vertex_pos: shader.vertex_position(vec4f)
    fb0: shader.fragment_output(0, vec4f)
    geom: shader.vertex_buffer(QuadVertex, nil)
    packed: shader.uniform(u32)
    uv: shader.varying(vec2f)
    vertex: fn() {
        self.uv = self.geom.pos
        self.vertex_pos = vec4f(self.geom.pos.x * 2.0 - 1.0, self.geom.pos.y * 2.0 - 1.0, 0.0, 1.0)
    }
    fragment: fn() {
        var acc = 0.0
        for i in 0..4 {
            let shift = i * 8
            let byte = (self.packed >> shift) & 255u
            acc += f32(byte) / 255.0
        }
        let v = clamp(acc * 0.25 + fract(self.uv.x), 0.0, 1.0)
        self.fb0 = vec4f(v, self.uv.y, 0.5, 1.0)
    }
}
"#;

#[test]
fn compile_draw_quad_color_text_stroke_and_loops_all_three_arches() {
    for arch in ALL_ARCHES {
        let (quad, _) = compile_splash_draw(arch, "DrawQuad.splash", SHADER_DRAW_QUAD);
        assert_eq!(quad.geometry_words, 2);
        assert_eq!(quad.instance_words, 8);
        assert!(!quad.varyings.is_empty());
        assert!(quad.vertex.rsrc1 != 0 && quad.fragment.rsrc1 != 0);

        let (color, _) = compile_splash_draw(arch, "DrawColor.splash", SHADER_DRAW_COLOR);
        assert!(!color.uniforms.is_empty());

        let (text, _) = compile_splash_draw(arch, "DrawText.splash", SHADER_DRAW_TEXT);
        assert_eq!(text.textures.len(), 1);
        assert!(text.textures[0].size_offset.is_some());
        assert!(text.fragment.uses_discard, "{arch:?}: DrawText must mark uses_discard");
        assert!(text.fragment.reads_fragcoord, "{arch:?}: DrawText must mark reads_fragcoord");
        assert_ne!(text.fragment.ps_input_ena & (0xF << 8), 0);
        let text_ps = decode_stream(arch, &text.fragment.code_words()).unwrap();
        assert!(
            text_ps.iter().any(|(_, i)| matches!(i, Inst::Mimg { .. })),
            "{arch:?}: DrawText PS must emit MIMG image_sample"
        );
        assert!(
            text_ps.iter().any(|(_, i)| matches!(i, Inst::Vop1 { src0: Src::Dpp16(_, _), .. })),
            "{arch:?}: DrawText PS must emit DPP16 quad_perm for dFdx/dFdy"
        );
        assert!(
            text_ps.iter().any(|(_, i)| matches!(i, Inst::Sopp { op: SoppOp::Waitcnt, .. })),
            "{arch:?}: DrawText PS must emit S_WAITCNT after texture/uniform loads"
        );

        let (stroke, _) = compile_splash_draw(arch, "DsoStroke.splash", SHADER_DSO_STROKE);
        assert!(stroke.varyings.len() >= 2);

        let (loop_sh, _) = compile_splash_draw(arch, "LoopBits.splash", SHADER_LOOP_AND_BITS);
        let loop_ps = decode_stream(arch, &loop_sh.fragment.code_words()).unwrap();
        assert!(
            loop_ps.iter().any(|(_, i)| matches!(
                i,
                Inst::Sopp { op: SoppOp::Branch | SoppOp::CbranchScc0 | SoppOp::CbranchScc1, .. }
            )),
            "{arch:?}: LoopBits PS must emit loop branch instructions"
        );
    }
}

const SHADER_VIDEO: &str = r#"
use mod.pod.*
use mod.math.*
use mod.shader
let QuadVertex = struct{ pos: vec2f }
{
    vertex_pos: shader.vertex_position(vec4f)
    fb0: shader.fragment_output(0, vec4f)
    geom: shader.vertex_buffer(QuadVertex, nil)
    ext_video: shader.texture_video()
    uv: shader.varying(vec2f)
    vertex: fn() {
        self.uv = self.geom.pos
        self.vertex_pos = vec4f(self.geom.pos.x, self.geom.pos.y, 0.0, 1.0)
    }
    fragment: fn() { self.fb0 = self.ext_video.sample_video(self.uv) }
}
"#;

#[test]
fn video_texture_samples_level_zero_all_three_arches() {
    for arch in ALL_ARCHES {
        let (video, _) = compile_splash_draw(arch, "DrawVideo.splash", SHADER_VIDEO);
        assert_eq!(video.textures.len(), 1);
        let ps = decode_stream(arch, &video.fragment.code_words()).unwrap();
        let ops: Vec<_> = ps.iter().filter_map(|(_, i)| match i { Inst::Mimg { op, .. } => Some(*op), _ => None }).collect();
        assert_eq!(ops, [MimgOp::ImageSampleL], "{arch:?}: a video sample reads level 0 without derivatives");
    }
}

#[test]
fn a_reused_uniform_bank_is_packed_like_a_new_one() {
    let (bin, _) = compile_splash_draw(AmdArch::Gfx11Rdna3, "DrawText.splash", SHADER_DRAW_TEXT);
    let copies = bin.bank_copies();
    let data: Vec<u8> = (1..=255).cycle().take(4096).collect();
    let blocks = [&data[..]; makepad_os_amd_isa::binary::block::COUNT];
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
    let empty = [&[][..]; makepad_os_amd_isa::binary::block::COUNT];
    bin.pack_bank_into(&[], &empty, &[[0.0; 2]], &mut kept).unwrap();
    assert!(kept.iter().all(|&b| b == 0));
}

#[test]
fn legacy_draw_binaries_must_fit_the_first_descriptor_group() {
    let (mut text, _) = compile_splash_draw(AmdArch::Gfx11Rdna3, "DrawText.splash", SHADER_DRAW_TEXT);
    for count in [8, 9] {
        while text.textures.len() < count {
            text.textures.push(makepad_os_amd_isa::AmdTexture {
                slot: text.textures.len() as u32, ..text.textures[0]
            });
        }
        let mut bytes = text.encode().unwrap();
        assert_eq!(AmdDrawBinary::decode(&bytes).unwrap(), text);
        bytes[8..10].copy_from_slice(&1u16.to_le_bytes());
        assert_eq!(AmdDrawBinary::decode(&bytes).is_ok(), count == 8);
    }
}

#[test]
fn emitted_descriptor_loads_read_the_uploaded_draw_table() {
    use makepad_os_amd_isa::{emit_stage, AmdStage, MirOp, MirProg, TexSampleKind};

    let family = AmdGpuFamily::Gfx11Rdna3;
    let (hw, db, alloc, id) = MockAmdHw::new(family, 1024 * 1024, 0, 0);
    let clock = FakeClock::default();
    let mut dev = AmdDevice::init(hw.clone(), db, &clock, alloc, id).unwrap();
    let rt = RenderTarget {
        gpu_va: 0, width: 1, height: 1, stride_bytes: 4, format: ColorTargetFormat::Rgba8888Linear,
    };
    let textures: Vec<_> = (0..64).map(|i| SqImgRsrc {
        words: std::array::from_fn(|w| 0x1234_0000 + i * 8 + w as u32),
    }).collect();
    let samplers: Vec<_> = (0..64).map(|i| SqImgSamp {
        words: std::array::from_fn(|w| 0x5678_0000 + i * 4 + w as u32),
    }).collect();
    let draw = AmdDrawCall {
        vertex_shader: AmdStageCode::default(),
        fragment_shader: AmdStageCode::default(),
        draw_mode: DrawMode::Triangles,
        vertex_count: 3,
        instance_count: 1,
        draw_start: 0,
        index_buf: None,
        vertex_bufs: &[SqBufRsrc { words: [1; 4] }, SqBufRsrc { words: [2; 4] }],
        uniform_buf: Some(SqBufRsrc { words: [3; 4] }),
        textures: &textures,
        samplers: &samplers,
        varying_count: 0,
        varying_flat_mask: 0,
        blend: BlendMode::Opaque,
        depth_test: false,
        viewport: Viewport::full(1, 1),
    };
    let sparse = AmdDrawCall {
        vertex_bufs: &[], uniform_buf: None, textures: &textures[..3], samplers: &samplers[..3], ..draw
    };
    dev.submit_frame(&clock, rt, None, &[sparse, draw]).unwrap();
    let draws = hw.executed_draws();
    assert_eq!(draws.len(), 2);
    let check = |base: u64, offset: u32, words: &[u32]| {
        let mut bytes = vec![0; words.len() * 4];
        assert!(hw.read_vm(0, base + u64::from(offset), &mut bytes));
        assert_eq!(bytes, words.iter().flat_map(|w| w.to_le_bytes()).collect::<Vec<_>>());
    };
    check(draws[0].desc_table_va, 0, &[0; 16]);
    check(draws[1].desc_table_va, 0, &[3; 4]);
    check(draws[1].desc_table_va, 16, &[1; 4]);
    check(draws[1].desc_table_va, 32, &[2; 4]);

    let mut prog = MirProg { uses_textures: true, ..Default::default() };
    let uv = prog.vreg();
    prog.push(MirOp::Const { dst: uv, bits: 0 });
    for slot in 0..64 {
        let dst = prog.vreg();
        prog.push(MirOp::TexSample {
            kind: TexSampleKind::Implicit, tex_slot: slot, samp_slot: slot,
            coord_x: uv, coord_y: uv, extra: None, dsts: [Some(dst), None, None, None],
        });
    }
    for arch in ALL_ARCHES {
        let stage = emit_stage(arch, AmdStage::Fragment, &prog).unwrap();
        let insts = decode_stream(arch, &stage.code_words).unwrap();
        let mut loads = insts.iter().filter_map(|&(_, i)| match i {
            Inst::Smem { op, sbase: 0, offset, .. } => Some((op, offset)),
            _ => None,
        });
        for slot in 0..64 {
            let (t, t_off) = loads.next().unwrap();
            let (s, s_off) = loads.next().unwrap();
            assert_eq!((t, s), (SmemOp::LoadDwordX8, SmemOp::LoadDwordX4));
            if slot < 8 {
                assert_eq!(t_off, 64 + 32 * slot as u32);
                assert_eq!(s_off, 320 + 16 * slot as u32);
            }
            for (call, executed) in [sparse, draw].iter().zip(&draws) {
                if slot < call.textures.len() {
                    check(executed.desc_table_va, t_off, &call.textures[slot].words);
                    check(executed.desc_table_va, s_off, &call.samplers[slot].words);
                }
            }
        }
        assert_eq!(loads.next(), None);
    }
}

/// Build a real compute kernel `vec_add_lds`:
/// `shared[lid.x] = a[gid.x] + b[gid.x]; barrier(); out[gid.x] = shared[lid.x] * scale;`
fn build_vec_add_lds_ir() -> (IrModule, FuncId) {
    let mut m = IrModule::new();
    let v3u = m.ty(IrTy::Vec(3, IrScalar::U32));
    let arr_f32 = m.ty(IrTy::Array(TY_F32, 0));
    let lds_f32 = m.ty(IrTy::Array(TY_F32, 64));

    let g_a = m.global(IrGlobalKind::Io(IrIo::Storage(false)), LiveId::from_str("a"), arr_f32);
    let g_b = m.global(IrGlobalKind::Io(IrIo::Storage(false)), LiveId::from_str("b"), arr_f32);
    let g_out = m.global(IrGlobalKind::Io(IrIo::Storage(true)), LiveId::from_str("out"), arr_f32);
    let g_scale = m.global(IrGlobalKind::Io(IrIo::Uniform), LiveId::from_str("scale"), TY_F32);
    let g_n = m.global(IrGlobalKind::Io(IrIo::Uniform), LiveId::from_str("n"), TY_U32);
    let g_shared = m.global(IrGlobalKind::Io(IrIo::Workgroup), LiveId::from_str("tile"), lds_f32);

    let mut f = IrFunction::new("vec_add_lds".to_string(), TY_VOID);
    let l_gid = f.local(LiveId::from_str("gi"), 0, TY_U32, false, LocalKind::User);
    let l_lid = f.local(LiveId::from_str("li"), 0, TY_U32, false, LocalKind::User);

    let gid3 = f.expr(ExprKind::Builtin(Builtin::GlobalId, Vec::new()), v3u);
    let gx = f.expr(ExprKind::Swizzle(gid3, [0, 0, 0, 0], 1), TY_U32);
    let lid3 = f.expr(ExprKind::Builtin(Builtin::LocalId, Vec::new()), v3u);
    let lx = f.expr(ExprKind::Swizzle(lid3, [0, 0, 0, 0], 1), TY_U32);

    let gi_cond = f.expr(ExprKind::Local(l_gid), TY_U32);
    let n_expr = f.expr(ExprKind::Global(g_n), TY_U32);
    let cond = f.expr(ExprKind::Binary(BinOp::Lt, gi_cond, n_expr), TY_BOOL);

    let ga = f.expr(ExprKind::Global(g_a), arr_f32);
    let gi1 = f.expr(ExprKind::Local(l_gid), TY_U32);
    let a_val = f.expr(ExprKind::Index(ga, gi1), TY_F32);

    let gb = f.expr(ExprKind::Global(g_b), arr_f32);
    let gi2 = f.expr(ExprKind::Local(l_gid), TY_U32);
    let b_val = f.expr(ExprKind::Index(gb, gi2), TY_F32);

    let sum = f.expr(ExprKind::Binary(BinOp::Add, a_val, b_val), TY_F32);

    let gsh1 = f.expr(ExprKind::Global(g_shared), lds_f32);
    let li1 = f.expr(ExprKind::Local(l_lid), TY_U32);
    let tile_dst = f.expr(ExprKind::Index(gsh1, li1), TY_F32);

    let gsh2 = f.expr(ExprKind::Global(g_shared), lds_f32);
    let li2 = f.expr(ExprKind::Local(l_lid), TY_U32);
    let tile_src = f.expr(ExprKind::Index(gsh2, li2), TY_F32);

    let scale = f.expr(ExprKind::Global(g_scale), TY_F32);
    let scaled = f.expr(ExprKind::Binary(BinOp::Mul, tile_src, scale), TY_F32);

    let gout = f.expr(ExprKind::Global(g_out), arr_f32);
    let gi3 = f.expr(ExprKind::Local(l_gid), TY_U32);
    let out_dst = f.expr(ExprKind::Index(gout, gi3), TY_F32);
    let barrier_expr = f.expr(ExprKind::Builtin(Builtin::WorkgroupBarrier, Vec::new()), TY_VOID);

    f.body = vec![
        Stmt::Local(l_gid, gx),
        Stmt::Local(l_lid, lx),
        Stmt::If(
            cond,
            vec![
                Stmt::Assign(tile_dst, sum),
                Stmt::Expr(barrier_expr),
                Stmt::Assign(out_dst, scaled),
            ],
            Vec::new(),
        ),
        Stmt::Return(NO_EXPR),
    ];
    m.functions.push(f);
    let entry = (m.functions.len() - 1) as FuncId;
    m.workgroup = [64, 1, 1];
    let layout = compute_layout(&m).expect("compute_layout");
    assert!(layout.shared_bytes >= 256);
    (m, entry)
}

#[test]
fn compute_group_count_reads_dispatch_grid_all_three_arches() {
    use makepad_os_amd::eng3d::emit_compute_dispatch;
    use makepad_os_amd::pm4::{pkt3, pkt3_header, Pm4Buf};
    use makepad_os_amd::regs::pm4_reg;

    // out[group_id.x] = num_workgroups
    let mut m = IrModule::new();
    let v3u = m.ty(IrTy::Vec(3, IrScalar::U32));
    let arr = m.ty(IrTy::Array(v3u, 0));
    let out = m.global(IrGlobalKind::Io(IrIo::Storage(true)), LiveId::from_str("out"), arr);
    let mut f = IrFunction::new("grid".to_string(), TY_VOID);
    let buf = f.expr(ExprKind::Global(out), arr);
    let id = f.expr(ExprKind::Builtin(Builtin::GroupId, Vec::new()), v3u);
    let x = f.expr(ExprKind::Swizzle(id, [0; 4], 1), TY_U32);
    let dst = f.expr(ExprKind::Index(buf, x), v3u);
    let count = f.expr(ExprKind::Builtin(Builtin::GroupCount, Vec::new()), v3u);
    f.body = vec![Stmt::Assign(dst, count), Stmt::Return(NO_EXPR)];
    m.functions.push(f);
    m.workgroup = [8, 4, 2];

    for family in [AmdGpuFamily::Gfx9Vega, AmdGpuFamily::Gfx10_3Rdna2, AmdGpuFamily::Gfx11Rdna3] {
        let arch = AmdArch::from_family(family);
        let bin = AmdComputeBinary::compile_for_arch(arch, &m, 0).unwrap();
        let dispatch = AmdComputeDispatch {
            shader: AmdStageCode { rsrc2: bin.stage.rsrc2, ..Default::default() },
            grid: [17, 11, 3],
            workgroup: bin.workgroup,
            user_data: &[],
            param_va: 0x1234_5678_9000,
        };
        let mut pm4 = Pm4Buf::new();
        emit_compute_dispatch(&mut pm4, family, &dispatch);
        let ud = pm4.as_slice().windows(7).find(|p| {
            p[0] == pkt3_header(pkt3::SET_SH_REG, 6, true)
                && p[1] == pm4_reg::COMPUTE_USER_DATA_0 - pm4_reg::SH_REG_BASE
        }).expect("compute user SGPR packet");
        let words = &ud[2..];
        assert_eq!(&words[..2], &[0x5678_9000, 0x1234]);
        let direct = pm4.as_slice().windows(5)
            .find(|p| p[0] == pkt3_header(pkt3::DISPATCH_DIRECT, 4, true)).unwrap();
        assert_eq!(&direct[1..4], &dispatch.grid);
        assert_eq!((bin.stage.rsrc2 >> 1) & 0x1f, 5);
        assert_eq!((bin.stage.rsrc2 >> 7) & 7, 7);
        let insts = decode_stream(arch, &bin.stage.code_words()).unwrap();
        let sources: Vec<_> = insts.iter().filter_map(|(_, inst)| match inst {
            Inst::Vop1 { op: Vop1Op::MovB32, src0: Src::Sgpr(s), .. } => Some(*s as usize),
            _ => None,
        }).collect();
        assert_eq!(sources, [2, 3, 4, 5, 6, 7], "{arch:?}: grid followed by workgroup IDs");
        assert_eq!([words[sources[0]], words[sources[1]], words[sources[2]]], direct[1..4]);
    }
}

#[test]
fn compute_rejects_uniform_buffer() {
    let (mut ir, entry) = build_vec_add_lds_ir();
    let scale = ir.globals.iter_mut()
        .find(|g| matches!(g.kind, IrGlobalKind::Io(IrIo::Uniform))).unwrap();
    scale.kind = IrGlobalKind::Io(IrIo::UniformBuffer);
    let err = AmdComputeBinary::compile_for_arch(AmdArch::Gfx11Rdna3, &ir, entry).unwrap_err();
    assert!(err.contains("AMD compute uniform buffers (UBOs) are unsupported"), "{err}");
}

#[test]
fn compile_compute_kernel_with_lds_and_barrier_all_three_arches() {
    let (ir, entry) = build_vec_add_lds_ir();

    for arch in ALL_ARCHES {
        let bin = AmdComputeBinary::compile_for_arch(arch, &ir, entry)
            .unwrap_or_else(|e| panic!("compute compile ({arch:?}) failed: {e}"));
        assert_eq!(bin.arch, arch);
        assert_eq!(bin.workgroup, [64, 1, 1]);
        assert!(bin.stage.lds_blocks >= 1);
        assert_eq!(bin.entry_name, "vec_add_lds");
        assert!(bin.slots.len() >= 5);

        let raw = bin.encode().expect("encode compute MKPAMD1");
        assert_eq!(&raw[0..8], &MKPAMD_MAGIC);
        let decoded_bin = AmdComputeBinary::decode(&raw).expect("decode compute MKPAMD1");
        assert_eq!(decoded_bin, bin);
        let mut old = raw.clone();
        old[8..10].copy_from_slice(&1u16.to_le_bytes());
        assert!(AmdComputeBinary::decode(&old).is_err());

        // Corrupt 1 bit -> CRC-32 must reject.
        let mut corrupt = raw.clone();
        corrupt[22] ^= 0x01;
        assert!(AmdComputeBinary::decode(&corrupt).is_err());

        // Decode machine instructions and verify GLOBAL + DS + S_BARRIER + S_WAITCNT + S_ENDPGM.
        let insts = decode_stream(arch, &bin.stage.code_words())
            .unwrap_or_else(|e| panic!("compute decode ({arch:?}) failed: {e}"));
        assert_vgpr_bounds(&insts, bin.stage.vgpr_count, &format!("vec_add_lds {arch:?}"));
        assert!(insts.iter().any(|(_, i)| matches!(i, Inst::Global { op: GlobalOp::LoadDword, .. })));
        assert!(insts.iter().any(|(_, i)| matches!(i, Inst::Global { op: GlobalOp::StoreDword, .. })));
        assert!(insts.iter().any(|(_, i)| matches!(i, Inst::Ds { op: DsOp::WriteB32, .. })));
        assert!(insts.iter().any(|(_, i)| matches!(i, Inst::Ds { op: DsOp::ReadB32, .. })));
        assert!(insts.iter().any(|(_, i)| matches!(i, Inst::Sopp { op: SoppOp::Barrier, .. })));
        assert!(insts.iter().any(|(_, i)| matches!(i, Inst::Sopp { op: SoppOp::Waitcnt, .. })));
        assert!(matches!(insts.last(), Some((_, Inst::Sopp { op: SoppOp::Endpgm, .. }))));
    }
}

#[test]
fn execute_compiled_draw_and_compute_on_mock_amd_hw_all_three_arches() {
    let cases = [
        (AmdGpuFamily::Gfx9Vega, AmdArch::Gfx9Vega),
        (AmdGpuFamily::Gfx10_3Rdna2, AmdArch::Gfx10_3Rdna2),
        (AmdGpuFamily::Gfx11Rdna3, AmdArch::Gfx11Rdna3),
    ];
    let (compute_ir, compute_entry) = build_vec_add_lds_ir();

    for (family, arch) in cases {
        let (quad, _) = compile_splash_draw(arch, "DrawQuad.splash", SHADER_DRAW_QUAD);
        let compute = AmdComputeBinary::compile_for_arch(arch, &compute_ir, compute_entry)
            .expect("compile compute");

        let (hw, db, alloc, dev_id) = MockAmdHw::new(family, 8 * 1024 * 1024, 64, 32);
        let hw_probe = hw.clone();
        let clock = FakeClock::default();
        let mut dev = AmdDevice::init(hw, db, &clock, alloc, dev_id)
            .unwrap_or_else(|e| panic!("AmdDevice::init({family:?}) failed: {e:?}"));

        // Upload VS, PS, CS with GPU W^X (`SHADER_RX`).
        let vs_buf = dev.alloc.alloc_gpu(quad.vertex.code_bytes.len().max(PAGE_SIZE), PAGE_SIZE).unwrap();
        let ps_buf = dev.alloc.alloc_gpu(quad.fragment.code_bytes.len().max(PAGE_SIZE), PAGE_SIZE).unwrap();
        let cs_buf = dev.alloc.alloc_gpu(compute.stage.code_bytes.len().max(PAGE_SIZE), PAGE_SIZE).unwrap();
        dev.alloc.write_buf(&vs_buf, 0, &quad.vertex.code_bytes);
        dev.alloc.write_buf(&ps_buf, 0, &quad.fragment.code_bytes);
        dev.alloc.write_buf(&cs_buf, 0, &compute.stage.code_bytes);
        dev.map_identity_and_flush(&clock, vs_buf.pa, vs_buf.len, VmFlags::SHADER_RX).unwrap();
        dev.map_identity_and_flush(&clock, ps_buf.pa, ps_buf.len, VmFlags::SHADER_RX).unwrap();
        dev.map_identity_and_flush(&clock, cs_buf.pa, cs_buf.len, VmFlags::SHADER_RX).unwrap();

        // Render target + vertex/uniform buffers.
        let rt_buf = dev.alloc.alloc_gpu(64 * 32 * 4, PAGE_SIZE).unwrap();
        let vb_buf = dev.alloc.alloc_gpu(PAGE_SIZE, PAGE_SIZE).unwrap();
        let ubo_buf = dev.alloc.alloc_gpu(PAGE_SIZE, PAGE_SIZE).unwrap();
        let param_buf = dev.alloc.alloc_gpu(PAGE_SIZE, PAGE_SIZE).unwrap();
        dev.map_identity_and_flush(&clock, rt_buf.pa, rt_buf.len, VmFlags::DMA_RW).unwrap();
        dev.map_identity_and_flush(&clock, vb_buf.pa, vb_buf.len, VmFlags::DMA_RO).unwrap();
        dev.map_identity_and_flush(&clock, ubo_buf.pa, ubo_buf.len, VmFlags::DMA_RO).unwrap();
        dev.map_identity_and_flush(&clock, param_buf.pa, param_buf.len, VmFlags::DMA_RO).unwrap();

        let rt = RenderTarget {
            gpu_va: rt_buf.pa,
            width: 64,
            height: 32,
            stride_bytes: 64 * 4,
            format: ColorTargetFormat::Bgra8888Linear,
        };
        let vbufs = [SqBufRsrc::raw(family, vb_buf.pa, 64, 8)];
        let texs = [SqImgRsrc::linear_2d(family, vb_buf.pa, 4, 4, 4, TexFormat::Rgba8Unorm)];
        let samps = [SqImgSamp::new(
            makepad_os_amd::eng3d::FilterMode::Linear,
            makepad_os_amd::eng3d::WrapMode::ClampToEdge,
            makepad_os_amd::eng3d::WrapMode::ClampToEdge,
        )];
        let draw = AmdDrawCall {
            vertex_shader: AmdStageCode {
                code_va: vs_buf.pa,
                rsrc1: quad.vertex.rsrc1,
                rsrc2: quad.vertex.rsrc2,
                rsrc3: 0,
                vgpr_count: quad.vertex.vgpr_count,
                sgpr_count: quad.vertex.sgpr_count,
                lds_blocks: quad.vertex.lds_blocks,
                uses_discard: false,
                reads_fragcoord: false,
                ps_input_ena: 0,
                ps_input_addr: 0,
            },
            fragment_shader: AmdStageCode {
                code_va: ps_buf.pa,
                rsrc1: quad.fragment.rsrc1,
                rsrc2: quad.fragment.rsrc2,
                rsrc3: 0,
                vgpr_count: quad.fragment.vgpr_count,
                sgpr_count: quad.fragment.sgpr_count,
                lds_blocks: quad.fragment.lds_blocks,
                uses_discard: quad.fragment.uses_discard,
                reads_fragcoord: quad.fragment.reads_fragcoord,
                ps_input_ena: quad.fragment.ps_input_ena,
                ps_input_addr: quad.fragment.ps_input_addr,
            },
            draw_mode: DrawMode::Triangles,
            vertex_count: 6,
            instance_count: 2,
            draw_start: 0,
            index_buf: Some((vb_buf.pa, IndexType::Uint16, 6)),
            vertex_bufs: &vbufs,
            uniform_buf: Some(SqBufRsrc::raw(family, ubo_buf.pa, 256, 0)),
            textures: &texs,
            samplers: &samps,
            varying_count: quad.varyings.len() as u8,
            varying_flat_mask: 0,
            blend: BlendMode::PremultipliedAlpha,
            depth_test: false,
            viewport: Viewport::full(64, 32),
        };
        dev.submit_frame(&clock, rt, Some([0.2, 0.4, 0.8, 1.0]), &[draw])
            .expect("submit_frame");

        // Submit compiled compute kernel.
        let dispatch = AmdComputeDispatch {
            shader: AmdStageCode {
                code_va: cs_buf.pa,
                rsrc1: compute.stage.rsrc1,
                rsrc2: compute.stage.rsrc2,
                rsrc3: 0,
                vgpr_count: compute.stage.vgpr_count,
                sgpr_count: compute.stage.sgpr_count,
                lds_blocks: compute.stage.lds_blocks,
                uses_discard: false,
                reads_fragcoord: false,
                ps_input_ena: 0,
                ps_input_addr: 0,
            },
            grid: [4, 1, 1],
            workgroup: compute.workgroup,
            user_data: &[param_buf.pa as u32, (param_buf.pa >> 32) as u32],
            param_va: param_buf.pa,
        };
        dev.submit_compute(&clock, &dispatch).expect("submit_compute");

        let draws = hw_probe.executed_draws();
        let dispatches = hw_probe.executed_dispatches();
        assert_eq!(draws.len(), 1, "{family:?}: expected 1 executed draw");
        assert_eq!(draws[0].vs_code_va, vs_buf.pa);
        assert_eq!(draws[0].ps_code_va, ps_buf.pa);
        assert_eq!(draws[0].instance_count, 2);
        assert_eq!(dispatches.len(), 1, "{family:?}: expected 1 executed compute dispatch");
        assert_eq!(dispatches[0].cs_code_va, cs_buf.pa);
        assert_eq!(dispatches[0].param_va, param_buf.pa);
        assert_eq!(dispatches[0].grid, [4, 1, 1]);
        assert!(hw_probe.vm_faults().is_empty(), "{family:?}: unexpected VM faults");

        // Verify framebuffer received clear pixels.
        let mut px = [0u8; 4];
        dev.alloc.read_buf(&rt_buf, 0, &mut px);
        assert_ne!(px, [0, 0, 0, 0], "{family:?}: framebuffer remained zero");
    }
}
