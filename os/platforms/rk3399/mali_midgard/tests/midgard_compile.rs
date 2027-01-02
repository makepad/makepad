//! Comprehensive unit & integration tests for the clean-room ARM Midgard (Mali-T860)
//! 128-bit VLIW ISA, bundler, ShaderIR compiler, and `MKPMAL1` binary container.

use makepad_os_mali::desc::{
    AttributeBuffer, AttributeMeta, BlendMode, ColorTargetFormat, DrawMode, MaliFormat, swizzle,
};
use makepad_os_mali::draw::{MaliDrawCall, MaliStageCode};
use makepad_os_mali::jm::MaliDevice;
use makepad_os_mali::mmu::{MapFlags, PAGE_SIZE};
use makepad_os_mali::mock::{FakeClock, MockMaliHw};
use makepad_os_mali::GpuAlloc;
use makepad_os_mali_midgard::binary::{block, MaliDrawBinary, MaliField, MaliVarying, COMPILER_ABI_VERSION, MKPMAL_MAGIC};
use makepad_os_mali_midgard::clip_probes::{all_clip_probes, ClipProbe};
use makepad_os_mali_midgard::f16_probes::{all_f16_probes, check_bgra8_within_1_lsb, encode_bundles, rgba_to_bgra8, F16ProbeStage};
use makepad_os_mali_midgard::isa::*;
use makepad_os_mali_midgard::pack::{pack_program, MirOp, MirPrecision, MirProg, PackedAttribute, PackedFormat, VReg};
use makepad_shader::makepad_live_id::LiveId;
use makepad_script::shader_backend::ShaderBackend;
use makepad_script::shader_ir_draw::{compile_draw_shader_ir_with, IrCompileOptions};
use makepad_script::{ScriptMod, ScriptVm, ScriptVmBase, ScriptVmHost};

/// Evaluate a Splash draw shader object, compile to `ShaderIr`, run `MaliDrawBinary::compile_dialect`,
/// and decode back through `MaliDrawBinary::decode`.
fn compile_splash_mali(src: &str) -> Result<(MaliDrawBinary, Vec<u8>), String> {
    with_splash_ir(src, |output, vm| {
        let mut ir = output.ir.clone();
        let raw = MaliDrawBinary::compile_dialect(output, &mut ir, vm)?;
        let bin = MaliDrawBinary::decode(&raw)?;
        assert_eq!(bin.encode()?, raw, "MKPMAL1 re-encode is byte-identical");
        assert_writeout_repeats(&bin);
        Ok((bin, raw))
    })
}

/// The fragment stage ends in its only writeout, which branches back to itself and does not read
/// a register it writes, so the hardware can execute it any number of times.
fn assert_writeout_repeats(bin: &MaliDrawBinary) {
    let code = decode_stream(bin.fragment.first_tag, &bin.fragment.code_bytes).unwrap();
    let mut writes = code.iter().filter_map(|(off, tag, b)| match b {
        Bundle::Alu(a) if a.is_writeout() => Some((*off, *tag, a)),
        _ => None,
    });
    let (off, tag, write) = writes.next().unwrap();
    assert!(writes.next().is_none());
    assert_eq!(off + tag.byte_len(), bin.fragment.code_bytes.len());
    let branch = write.branch.unwrap();
    assert_eq!((branch.dest_tag, branch.offset), (tag, -(tag.quadwords() as i32)));
    let ops: Vec<_> = [write.vmul, write.vadd, write.vlut].into_iter().flatten().collect();
    assert!(ops.iter().all(|w| ops.iter().all(|r| r.src1 != w.dst && r.src2 != w.dst)), "{write:?}");
}

fn with_splash_ir<T>(
    src: &str,
    compile: impl FnOnce(&makepad_shader::shader_output::ShaderOutput, &ScriptVm) -> Result<T, String>,
) -> Result<T, String> {
    let mut host = ScriptVmHost::new(0i32, ());
    let mut vm = ScriptVm { host: host.host_context(), bx: Box::new(ScriptVmBase::new()) };
    vm.capture_errors();
    let code = format!("use mod.pod.*\nuse mod.math.*\nuse mod.shader\n{src}");
    let value = vm.eval(ScriptMod::new("", "", "mali_draw.splash", 0, 0, &code, &[]));
    let errors = vm.take_errors();
    if !errors.is_empty() {
        return Err(format!("splash eval errors: {errors:?}"));
    }
    let obj = value.as_object().ok_or("expected draw shader object")?;
    let output = compile_draw_shader_ir_with(
        &mut vm,
        obj,
        &IrCompileOptions::new(ShaderBackend::Metal, false, false, false, false),
    );
    if output.has_errors {
        return Err(output.errors.join("\n"));
    }
    compile(&output, &vm)
}

#[test]
fn midgard_isa_tags_and_bundle_bitfields_roundtrip() {
    // 1. ALU_8 with inline 128-bit constant (r26) + FMOV (0x30) + lookahead next_tag.
    let alu = VectorAlu {
        unit: AluUnit::Vmul,
        op: AluOp::Fmov,
        reg_mode: RegMode::Bits32,
        dest_override: DestOverride::None,
        dst: 0,
        src1: reg::INLINE_CONST,
        src2: reg::INLINE_CONST,
        has_inline_const: true,
        mask: WriteMask::XYZW,
        swizzle1: Swizzle::XYZW,
        swizzle2: Swizzle::XYZW,
        mod1: SrcMod::NONE,
        mod2: SrcMod::NONE,
        outmod: OutMod::None,
    };
    let const_bits = [
        1.0f32.to_bits(),
        0.5f32.to_bits(),
        0.25f32.to_bits(),
        1.0f32.to_bits(),
    ];
    let b0 = Bundle::Alu(AluBundle::single(alu, Some(const_bits)));
    assert_eq!(b0.tag(), BundleTag::Alu8);
    assert_eq!(b0.quadwords(), 2);

    // 2. LDST_4 (0x5) pairing LD_ATTR_32 (0x94) + ST_VARY_32 (0xD4).
    let b1 = Bundle::Ldst(LdstBundle::pair(
        LdstWord::ld_attr(reg::LDST_DATA, 0, 0xF),
        LdstWord::st_vary(reg::LDST_DATA, 1, 0x3),
    ));
    assert_eq!(b1.tag(), BundleTag::LoadStore4);

    // 3. TEX_4 (0x3) 2D texture sample.
    let b2 = Bundle::Tex(TexBundle {
        op: TexOp::Sample2dImplicit,
        vertex_stage: false,
        texture_idx: 2,
        sampler_idx: 1,
        in_reg: reg::TEX_IO_0,
        out_reg: reg::TEX_IO_0,
        in_swizzle: Swizzle::XYZW,
        out_swizzle: Swizzle::XYZW,
        out_mask4: 0xF,
    });
    assert_eq!(b2.tag(), BundleTag::Texture4);

    // 4. Fragment WRITE_OUT terminator (4 B ctrl + 8 B VMUL fmov + 6 B branch_ext = 18 B -> ALU_8_WRITEOUT = 0xD).
    let b3 = Bundle::Alu(AluBundle::writeout_from(1, Swizzle::BGRA));
    assert_eq!(b3.tag(), BundleTag::Alu8Writeout);
    assert_eq!(b3.quadwords(), 2);

    // Pure writeout branch-only bundle fits in 1 quadword (ALU_4_WRITEOUT = 0xC).
    assert_eq!(AluBundle::empty().with_writeout().tag(), BundleTag::Alu4Writeout);

    // Discard: op 4, tag 0, offset constant 2, then the 16-bit condition.
    for (cond, word) in [
        (BranchCond::Always, DISCARD_ALWAYS),
        (BranchCond::IfTrue, [0x04, 0x04, 0x00, 0x00, 0xFE, 0xFF]),
        (BranchCond::IfFalse, [0x04, 0x04, 0x00, 0x00, 0x01, 0x00]),
    ] {
        assert_eq!(BranchExtended::discard(cond).encode(), word);
        assert_eq!(BranchExtended::decode(word), Some(BranchExtended::discard(cond)));
    }

    let bundles = [b0, b1, b2, b3];
    let first_tag = bundles[0].tag();
    let mut stream = Vec::new();
    for i in 0..bundles.len() {
        let next = if i + 1 < bundles.len() { bundles[i + 1].tag() } else { BundleTag::EndOfShader };
        stream.extend_from_slice(&bundles[i].encode(next));
    }
    assert_eq!(stream.len(), (2 + 1 + 1 + 2) * 16);

    let decoded = decode_stream(first_tag, &stream).unwrap();
    assert_eq!(decoded.len(), 4);
    for (i, (_, tag, b)) in decoded.iter().enumerate() {
        assert_eq!(*tag, bundles[i].tag());
        assert_eq!(*b, bundles[i]);
    }
}

#[test]
fn hand_built_passthrough_vertex_and_solid_color_writeout_fragment() {
    // Minimal pass-through vertex shader: LD_ATTR 0 -> ST_VARY 0 (gl_Position).
    let mut vs = MirProg::default();
    let p = [vs.vreg(), vs.vreg(), vs.vreg(), vs.vreg()];
    vs.push(MirOp::LoadAttrVec4 { dsts: [Some(p[0]), Some(p[1]), Some(p[2]), Some(p[3])], attr_index: 0 });
    vs.push(MirOp::StoreVaryVec4 {
        srcs: [Some(p[0]), Some(p[1]), Some(p[2]), Some(p[3])],
        vary_index: 0,
        prec: MirPrecision::F32,
    });
    let vs_packed = pack_program(&vs).unwrap();
    assert_eq!(vs_packed.first_tag, BundleTag::LoadStore4);
    assert_eq!(vs_packed.work_reg_count, 1, "4 scalar lanes pack into r0 with zero-copy StoreVaryVec4");
    let vs_dec = decode_stream(vs_packed.first_tag, &vs_packed.code_bytes).unwrap();
    assert!(vs_dec.iter().any(|(_, _, b)| matches!(b, Bundle::Ldst(l) if l.op0.op == LdstOp::LdAttr32)));
    assert!(vs_dec.iter().any(|(_, _, b)| matches!(b, Bundle::Ldst(l) if l.op0.op == LdstOp::StVary32 && l.op0.index == 0)));

    // Minimal solid-color fragment shader: constant orange -> WRITE_OUT r0.
    let mut fs = MirProg::default();
    let (r, g, b, a) = (fs.vreg(), fs.vreg(), fs.vreg(), fs.vreg());
    fs.push(MirOp::Const { dst: r, bits: 1.0f32.to_bits() });
    fs.push(MirOp::Const { dst: g, bits: 0.4f32.to_bits() });
    fs.push(MirOp::Const { dst: b, bits: 0.0f32.to_bits() });
    fs.push(MirOp::Const { dst: a, bits: 1.0f32.to_bits() });
    fs.push(MirOp::FragWriteOut { rgba: [Some(r), Some(g), Some(b), Some(a)] });
    let fs_packed = pack_program(&fs).unwrap();
    assert_eq!(fs_packed.work_reg_count, 2, "the color sits in r1, which the writeout moves to r0");
    let fs_dec = decode_stream(fs_packed.first_tag, &fs_packed.code_bytes).unwrap();
    assert!(matches!(
        fs_dec.last(),
        Some((_, BundleTag::Alu8Writeout, Bundle::Alu(a))) if a.is_writeout()
    ));
}

/// Real Makepad `DrawQuad` shader with `DrawPassUniforms`, `DrawListUniforms`,
/// `DrawCallUniforms`, `mat4 * vec4` transforms, nested `clamp`, and `depth_clip`.
const DRAW_QUAD: &str = r#"
let DrawPassUniforms = struct{
    camera_projection: mat4x4f,
    camera_view: mat4x4f,
    dpi_factor: f32,
    time: f32,
    pad0: f32,
    pad1: f32
}
let DrawCallUniforms = struct{
    zbias: f32,
    premultiplied: f32,
    pad0: f32,
    pad1: f32
}
let DrawListUniforms = struct{
    view_transform: mat4x4f,
    view_clip: vec4f,
    view_shift: vec2f,
    pad0: f32,
    pad1: f32
}
let QuadVertex = struct{ pos: vec2f }
{
    vertex_pos: shader.vertex_position(vec4f)
    fb0: shader.fragment_output(0, vec4f)
    draw_call: shader.uniform_buffer(DrawCallUniforms)
    draw_pass: shader.uniform_buffer(DrawPassUniforms)
    draw_list: shader.uniform_buffer(DrawListUniforms)
    geom: shader.vertex_buffer(QuadVertex, nil)
    rect_pos: shader.instance(vec2f)
    rect_size: shader.instance(vec2f)
    draw_clip: shader.instance(vec4f)
    draw_depth: shader.instance(f32)
    pos: shader.varying(vec2f)
    world: shader.varying(vec4f)
    vertex: fn() {
        let clipped = clamp(
            clamp(
                self.geom.pos * self.rect_size + self.rect_pos,
                self.draw_clip.xy,
                self.draw_clip.zw
            ) + self.draw_list.view_shift,
            self.draw_list.view_clip.xy,
            self.draw_list.view_clip.zw
        )
        self.pos = (clipped - self.rect_pos) / self.rect_size
        self.world = self.draw_list.view_transform * vec4f(
            clipped.x,
            clipped.y,
            self.draw_depth + self.draw_call.zbias,
            1.0
        )
        self.vertex_pos = self.draw_pass.camera_projection * (self.draw_pass.camera_view * self.world)
    }
    fragment: fn() {
        self.fb0 = vec4f(self.pos.x, self.pos.y, 0.25, 1.0)
    }
}"#;

#[test]
fn compiles_makepad_draw_quad_to_midgard_vliw() {
    let (bin, raw) = compile_splash_mali(DRAW_QUAD).unwrap();
    assert_eq!(&raw[0..8], &MKPMAL_MAGIC);
    assert!(bin.vertex.work_reg_count <= 16 && bin.fragment.work_reg_count <= 16);
    assert_eq!(bin.vertex.ubo_count, 1, "DrawPass/DrawList uniforms spill cleanly into UBO 0");
    assert!(bin.uniforms.iter().any(|u| u.block == block::PASS));
    assert!(bin.uniforms.iter().any(|u| u.block == block::DRAW_LIST));
    assert!(bin.uniforms.iter().any(|u| u.block == block::DRAW_CALL));

    // Verify vertex emits UBO loads and position+varying stores; fragment emits LD_VARY + WRITE_OUT.
    let v_dec = decode_stream(bin.vertex.first_tag, &bin.vertex.code_bytes).unwrap();
    assert!(v_dec.iter().any(|(_, _, b)| matches!(b, Bundle::Ldst(l) if l.op0.op == LdstOp::LdUboInt4)));
    assert!(v_dec.iter().any(|(_, _, b)| matches!(b, Bundle::Ldst(l) if l.op0.op == LdstOp::StVary32 && l.op0.index == 0)));

    let f_dec = decode_stream(bin.fragment.first_tag, &bin.fragment.code_bytes).unwrap();
    assert!(f_dec.iter().any(|(_, _, b)| matches!(b, Bundle::Ldst(l) if l.op0.op == LdstOp::LdVary32)));
    assert!(matches!(f_dec.last(), Some((_, _, Bundle::Alu(a))) if a.is_writeout()));

    // Corruption detection: flipping any bit breaks CRC-32 decode.
    let mut bad = raw.clone();
    bad[raw.len() - 5] ^= 0x01;
    assert!(MaliDrawBinary::decode(&bad).is_err());
}

/// Real Makepad `DrawColor` shader (premultiplied alpha instance color over quad geometry).
const DRAW_COLOR: &str = r#"{
    geom: shader.vertex_buffer(vec2f, nil)
    vertex_pos: shader.vertex_position(vec4f)
    fb0: shader.fragment_output(0, vec4f)
    rect_pos: shader.instance(vec2f)
    rect_size: shader.instance(vec2f)
    color: shader.instance(vec4f)
    screen_size: shader.uniform(vec2f)
    pos: shader.varying(vec2f)
    vertex: fn() {
        self.pos = self.geom
        let px = self.rect_pos + self.geom * self.rect_size
        let ndc = px / self.screen_size * 2.0 - vec2f(1.0, 1.0)
        self.vertex_pos = vec4f(ndc.x, -ndc.y, 0.0, 1.0)
    }
    fragment: fn() {
        self.fb0 = vec4f(self.color.xyz * self.color.w, self.color.w)
    }
}"#;

#[test]
fn compiles_makepad_draw_color_to_midgard_vliw() {
    let (bin, _) = compile_splash_mali(DRAW_COLOR).unwrap();
    assert_eq!(bin.vertex.uniform_reg_count, 0);
    assert!(bin.vertex.ubo_count >= 1, "cbuf0 uniforms load via silicon-proven LD_UBO_INT4");
    assert!(bin.varyings.iter().any(|v| v.interp == VaryInterp::Flat), "fragment instance color is flat varying");
    assert!(bin.fragment.work_reg_count <= 4);
}

/// Extended branch word of an unconditional discard.
const DISCARD_ALWAYS: [u8; 6] = [0x04, 0x04, 0x00, 0x00, 0xFF, 0xFF];

/// The fragment stage kills pixels, and every discard in its code bytes is [`DISCARD_ALWAYS`].
fn assert_discards(name: &str, bin: &MaliDrawBinary) {
    assert!(bin.fragment.uses_discard, "{name}");
    let code = &bin.fragment.code_bytes;
    let mut discards = 0;
    for (off, _, bundle) in decode_stream(bin.fragment.first_tag, code).unwrap() {
        let Bundle::Alu(a) = bundle else { continue };
        if a.branch.is_some_and(|br| br.op == BranchOp::Discard) {
            // A branch-only bundle: the word follows the 32-bit control word.
            assert_eq!(code[off + 4..off + 10], DISCARD_ALWAYS, "{name}: discard at {off:#x}");
            discards += 1;
        }
    }
    assert!(discards > 0, "{name}: no discard emitted");
}

/// Real Makepad `DrawText`-style glyph atlas shader: 2D texture `.sample()`, `.size()`,
/// `dFdx`/`dFdy`, `smoothstep`, `mix`, and `discard()`.
const DRAW_TEXT: &str = r#"{
    geom: shader.vertex_buffer(vec2f, nil)
    vertex_pos: shader.vertex_position(vec4f)
    fb0: shader.fragment_output(0, vec4f)
    rect: shader.instance(vec4f)
    uv_rect: shader.instance(vec4f)
    color: shader.instance(vec4f)
    atlas: shader.texture_2d(float)
    sharpness: shader.uniform(f32)
    uv: shader.varying(vec2f)
    vertex: fn() {
        self.uv = self.uv_rect.xy + self.geom * self.uv_rect.zw
        let p = self.rect.xy + self.geom * self.rect.zw
        self.vertex_pos = vec4f(p.x * 2.0 - 1.0, 1.0 - p.y * 2.0, 0.0, 1.0)
    }
    fragment: fn() {
        let texel = self.atlas.sample(self.uv)
        let sz = self.atlas.size()
        let dx = abs(dFdx(self.uv.x * sz.x))
        let dy = abs(dFdy(self.uv.y * sz.y))
        let width = max(dx + dy, 0.001) * self.sharpness
        let cov = smoothstep(0.5 - width, 0.5 + width, texel.x)
        if cov < 0.01 { discard() }
        let c = mix(vec4f(0.0, 0.0, 0.0, 0.0), self.color, cov)
        self.fb0 = vec4f(c.xyz * c.w, c.w)
    }
}"#;

#[test]
fn compiles_makepad_draw_text_with_tex_deriv_and_discard() {
    let (bin, _) = compile_splash_mali(DRAW_TEXT).unwrap();
    assert_eq!(bin.textures.len(), 1);
    assert!(bin.textures[0].size_offset.is_some(), "atlas.size() tracked in cbuf0");
    assert_discards("DrawText", &bin);

    let f_dec = decode_stream(bin.fragment.first_tag, &bin.fragment.code_bytes).unwrap();
    assert!(f_dec.iter().any(|(_, _, b)| matches!(b, Bundle::Tex(t) if t.op == TexOp::Sample2dImplicit)));
    assert!(f_dec.iter().any(|(_, _, b)| matches!(b, Bundle::Tex(t) if t.op == TexOp::Dfdx)));
    assert!(f_dec.iter().any(|(_, _, b)| matches!(b, Bundle::Tex(t) if t.op == TexOp::Dfdy)));
    assert!(f_dec.iter().any(|(_, _, b)| matches!(b, Bundle::Alu(a) if a.branch.is_some_and(|br| br.op == BranchOp::Discard))));
    assert!(matches!(f_dec.last(), Some((_, _, Bundle::Alu(a))) if a.is_writeout()));
}

/// A decoded video frame (`DrawWebNv12`): `sample_video` reads level 0 without derivatives.
const DRAW_VIDEO: &str = r#"{
    geom: shader.vertex_buffer(vec2f, nil)
    vertex_pos: shader.vertex_position(vec4f)
    fb0: shader.fragment_output(0, vec4f)
    image: shader.texture_video()
    uv: shader.varying(vec2f)
    vertex: fn() {
        self.uv = self.geom
        self.vertex_pos = vec4f(self.geom.x, self.geom.y, 0.0, 1.0)
    }
    fragment: fn() { self.fb0 = self.image.sample_video(self.uv) }
}"#;

#[test]
fn video_texture_samples_like_a_level_zero_2d_read() {
    let lod0 = DRAW_VIDEO
        .replace("image: shader.texture_video()", "image: shader.texture_2d(float)")
        .replace("self.image.sample_video(self.uv)", "self.image.sample_lod(self.uv, 0.0)");
    let ((video, _), (lod0, _)) = (compile_splash_mali(DRAW_VIDEO).unwrap(), compile_splash_mali(&lod0).unwrap());
    assert_eq!(video.textures.len(), 1);
    assert_eq!(video.fragment, lod0.fragment);
    assert_eq!(video.textures, lod0.textures);
}

#[test]
fn filters_share_an_image_without_shifting_the_next_binding() {
    use makepad_os_mali::desc::FilterMode;
    let (bin, _) = compile_splash_mali(r#"{
        geom: shader.vertex_buffer(vec2f, nil)
        vertex_pos: shader.vertex_position(vec4f)
        fb0: shader.fragment_output(0, vec4f)
        image: shader.texture_2d(float)
        mask: shader.texture_2d(float)
        uv: shader.varying(vec2f)
        vertex: fn() {
            self.uv = self.geom
            self.vertex_pos = vec4f(self.geom, 0.0, 1.0)
        }
        fragment: fn() {
            let a = self.image.sample(self.uv)
            let b = self.image.sample_nearest(self.uv, 0.0)
            let c = self.mask.sample(self.uv)
            self.fb0 = vec4f(a.x, b.x, c.x, self.image.size().x + self.mask.size().y)
        }
    }"#).unwrap();
    assert_eq!(bin.textures.len(), 3);
    assert_eq!(bin.textures.iter().map(|t| t.slot).collect::<Vec<_>>(), [0, 0, 1]);
    let sizes = [[16.0, 32.0], [64.0, 128.0]];
    let bound: Vec<_> = bin.textures.iter().map(|t| sizes[t.slot as usize]).collect();
    let mut bank = bin.pack_bank(&bin.bank_copies(), &[&[]; block::COUNT], &bound).unwrap();
    bank.resize(bank.len().next_multiple_of(16), 0);
    let fs = decode_stream(bin.fragment.first_tag, &bin.fragment.code_bytes).unwrap();
    let read = |t: &TexBundle, _: [f32; 4]| {
        assert_eq!(t.texture_idx, t.sampler_idx);
        let desc = bin.textures[t.texture_idx as usize];
        let value = match (desc.slot, desc.filter) {
            (0, FilterMode::Linear) => 0.25,
            (0, FilterMode::Nearest) => 0.5,
            (1, FilterMode::Linear) => 0.75,
            pair => panic!("unexpected image and filter {pair:?}"),
        };
        [value; 4]
    };
    let (out, _) = emulate_textured(&fs, bin.fragment.work_reg_count, &bank, &[], &[[0.0; 4]; 2], &[], &read);
    assert_eq!(out.map(f32::from_bits), [0.25, 0.5, 0.75, 144.0]);
}

#[test]
fn sample_2d_packs_both_coordinates_without_a_padding_move() {
    for prec in [MirPrecision::F32, MirPrecision::F16] {
        let mut p = MirProg::default();
        let [u, v] = core::array::from_fn(|_| p.vreg_with_prec(prec));
        p.push(MirOp::LoadVaryVec4 {
            dsts: [Some(u), Some(v), None, None], vary_index: 1, interp: VaryInterp::Flat, prec,
        });
        let dsts = core::array::from_fn(|_| Some(p.vreg()));
        p.push(MirOp::TexSample {
            op: TexOp::Sample2dImplicit, vertex_stage: false, texture_idx: 2, sampler_idx: 3,
            coord_x: v, coord_y: u, extra: None, dsts,
        });
        p.push(MirOp::FragWriteOut { rgba: dsts });
        let stage = pack_program(&p).unwrap();
        let code = decode_stream(stage.first_tag, &stage.code_bytes).unwrap();
        let moves = code.iter().filter_map(|(_, _, b)| match b {
            Bundle::Alu(a) => a.vmul.filter(|op| op.dst == reg::TEX_IO_0),
            _ => None,
        }).collect::<Vec<_>>();
        assert_eq!(moves.len(), 1);
        assert_eq!(moves[0].mask, WriteMask::XYZW);
        assert!(!moves[0].has_inline_const);
        let texel = |t: &TexBundle, input: [f32; 4]| {
            assert_eq!((t.texture_idx, t.sampler_idx), (2, 3));
            assert_eq!(input[..2], [0.75, 0.125]);
            [input[0], input[1], 0.5, 1.0]
        };
        let varyings = [[0.0; 4], [0.125, 0.75, 0.0, 0.0]];
        let (rgba, _) = emulate_textured(&code, stage.work_reg_count, &[], &[], &varyings, &[], &texel);
        assert_eq!(rgba.map(f32::from_bits), [0.75, 0.125, 0.5, 1.0]);
    }
}

/// Rigol DHO924S `DsoStroke`-like oscilloscope waveform shader: distance-to-segment SDF,
/// exponential phosphor persistence glow, trigonometric graticule, `if`/`else`, and `for` loop.
const DSO_STROKE: &str = r#"{
    geom: shader.vertex_buffer(vec2f, nil)
    vertex_pos: shader.vertex_position(vec4f)
    fb0: shader.fragment_output(0, vec4f)
    p0p1: shader.instance(vec4f)
    trace_color: shader.instance(vec4f)
    stroke_width: shader.uniform(f32)
    glow_gain: shader.uniform(f32)
    local_px: shader.varying(vec2f)
    seg_dir: shader.varying(vec2f)
    vertex: fn() {
        let a = self.p0p1.xy
        let b = self.p0p1.zw
        let d = b - a
        let len = max(length(d), 0.0001)
        let dir = d / len
        let nrm = vec2f(-dir.y, dir.x)
        let pad = self.stroke_width * 2.0
        let p = a + dir * (self.geom.x * len) + nrm * ((self.geom.y - 0.5) * pad)
        self.local_px = p - a
        self.seg_dir = d
        self.vertex_pos = vec4f(p.x * 2.0 - 1.0, 1.0 - p.y * 2.0, 0.0, 1.0)
    }
    fragment: fn() {
        let pa = self.local_px
        let ba = self.seg_dir
        let h = clamp(dot(pa, ba) / max(dot(ba, ba), 0.00001), 0.0, 1.0)
        let dist = length(pa - ba * h)
        let core = 1.0 - smoothstep(self.stroke_width * 0.4, self.stroke_width, dist)
        var glow = 0.0
        for i in 0..3 {
            let fi = f32(i) + 1.0
            glow = glow + exp(-dist * fi * self.glow_gain) * (0.3 / fi)
        }
        let intensity = clamp(core + glow, 0.0, 1.0)
        let ripple = 0.95 + 0.05 * sin(pa.x * 12.0) * cos(pa.y * 12.0)
        let alpha = clamp(intensity * ripple, 0.0, 1.0)
        self.fb0 = vec4f(self.trace_color.xyz * alpha, alpha)
    }
}"#;

#[test]
fn compiles_dso_stroke_oscilloscope_shader_and_runs_on_mock_mali_t860() {
    let (bin, _) = compile_splash_mali(DSO_STROKE).unwrap();
    assert!(bin.vertex.work_reg_count <= 16);
    assert!(bin.fragment.work_reg_count <= 16);

    // Verify fragment has loop backward branch + VLUT math (Fsqrt/Fexp2/Fsin/Fcos).
    let f_dec = decode_stream(bin.fragment.first_tag, &bin.fragment.code_bytes).unwrap();
    assert!(f_dec.iter().any(|(_, _, b)| matches!(
        b,
        Bundle::Alu(a) if a.branch.is_some_and(|br| br.op == BranchOp::Jump && br.offset < 0)
    )), "for loop emits backward branch");
    assert!(f_dec.iter().any(|(_, _, b)| matches!(
        b,
        Bundle::Alu(a) if a.vlut.is_some_and(|v| v.op == AluOp::Fexp2)
    )), "phosphor glow emits VLUT Fexp2");

    // End-to-end driver integration: upload compiled Midgard code to MockMaliHw & submit frame!
    let (hw, alloc) = MockMaliHw::new(16 * 1024 * 1024);
    let clock = FakeClock::default();
    let mut dev = MaliDevice::init(hw.clone(), &clock, alloc).unwrap();

    let (w, h) = (1024u32, 600u32);
    let stride = w * 4;
    let fb = dev.alloc.alloc_gpu((stride * h) as usize, PAGE_SIZE).unwrap();
    let vs_buf = dev.alloc.alloc_gpu(bin.vertex.code_bytes.len().next_multiple_of(PAGE_SIZE), PAGE_SIZE).unwrap();
    let fs_buf = dev.alloc.alloc_gpu(bin.fragment.code_bytes.len().next_multiple_of(PAGE_SIZE), PAGE_SIZE).unwrap();
    let vb_buf = dev.alloc.alloc_gpu(PAGE_SIZE, PAGE_SIZE).unwrap();
    let inst_buf = dev.alloc.alloc_gpu(PAGE_SIZE, PAGE_SIZE).unwrap();
    let uni_buf = dev.alloc.alloc_gpu(PAGE_SIZE, PAGE_SIZE).unwrap();

    dev.alloc.write_buf(&vs_buf, 0, &bin.vertex.code_bytes);
    dev.alloc.write_buf(&fs_buf, 0, &bin.fragment.code_bytes);
    dev.map_identity_and_flush(&clock, vs_buf.pa, vs_buf.len, MapFlags::SHADER_RX).unwrap();
    dev.map_identity_and_flush(&clock, fs_buf.pa, fs_buf.len, MapFlags::SHADER_RX).unwrap();
    dev.map_identity_and_flush(&clock, vb_buf.pa, vb_buf.len, MapFlags::DMA_RO).unwrap();
    dev.map_identity_and_flush(&clock, inst_buf.pa, inst_buf.len, MapFlags::DMA_RO).unwrap();
    dev.map_identity_and_flush(&clock, uni_buf.pa, uni_buf.len, MapFlags::DMA_RO).unwrap();

    let attrs = [
        AttributeBuffer::linear(vb_buf.pa, 8, 32),
        AttributeBuffer::instanced_pot(inst_buf.pa, 32, 32 * 512, 2),
    ];
    let attr_meta = [
        AttributeMeta::new(0, MaliFormat::Rg32F, swizzle::RG01, 0),
        AttributeMeta::new(1, MaliFormat::Rgba32F, swizzle::RGBA, 0),
        AttributeMeta::new(1, MaliFormat::Rgba32F, swizzle::RGBA, 16),
    ];
    let vary_meta: Vec<AttributeMeta> = bin
        .varyings
        .iter()
        .map(|v| AttributeMeta::new(1, MaliFormat::lanes_for(v.lanes, v.is_f16), swizzle::RGBA, v.byte_offset))
        .collect();

    let draw = MaliDrawCall {
        vertex_shader: MaliStageCode {
            code_va: vs_buf.pa,
            first_tag: bin.vertex.first_tag as u8,
            work_reg_count: bin.vertex.work_reg_count,
            uniform_reg_count: bin.vertex.uniform_reg_count,
            uses_discard: false,
            reads_fragcoord: false,
        },
        fragment_shader: MaliStageCode {
            code_va: fs_buf.pa,
            first_tag: bin.fragment.first_tag as u8,
            work_reg_count: bin.fragment.work_reg_count,
            uniform_reg_count: bin.fragment.uniform_reg_count,
            uses_discard: bin.fragment.uses_discard,
            reads_fragcoord: bin.fragment.reads_fragcoord,
        },
        draw_mode: DrawMode::Triangles,
        vertex_count: 6,
        instance_count: 256,
        draw_start: 0,
        index_buf: None,
        attributes: &attrs,
        attribute_meta: &attr_meta,
        varying_meta: &vary_meta,
        varying_stride: bin.varying_stride_bytes(),
        push_uniforms_va: uni_buf.pa,
        ubos: &[],
        textures: &[],
        samplers: &[],
        blend: BlendMode::PremultipliedAlpha,
        viewport: None,
    };

    dev.submit_frame(
        &clock,
        fb.pa,
        w,
        h,
        stride,
        ColorTargetFormat::Bgra8888Linear,
        Some([0.04, 0.05, 0.07, 1.0]),
        &[draw],
    )
    .unwrap();

    assert_eq!(hw.executed_jobs().len(), 3, "VERTEX -> TILER -> FRAGMENT executed cleanly");
}

#[test]
fn emulates_draw_quad_vertex_shader_bit_exact() {
    let (bin, _) = compile_splash_mali(DRAW_QUAD).unwrap();
    let v_dec = decode_stream(bin.vertex.first_tag, &bin.vertex.code_bytes).unwrap();
    eprintln!(
        "DRAW_QUAD VS: bundles={} work_regs={} ubo_count={} geom_words={} inst_words={} cbuf0_bytes={}",
        v_dec.len(),
        bin.vertex.work_reg_count,
        bin.vertex.ubo_count,
        bin.geometry_words,
        bin.instance_words,
        bin.cbuf0_bytes,
    );
    // Build exact Makepad 1024x600 DrawQuad cbuf0, vb, inst!
    // PassUniforms: ortho(0..1024, 0..600) + view=I + dpi=1.0 + time=0.0 + pad0 + pad1 (36 floats = 144 B)
    let mut pass_f = vec![0.0f32; 36];
    // Column-major ortho matching Makepad: x' = 2*x/1024 - 1, y' = 1 - 2*y/600, z' = z/1000, w' = 1
    pass_f[0] = 2.0 / 1024.0;
    pass_f[5] = -2.0 / 600.0;
    pass_f[10] = 0.001;
    pass_f[12] = -1.0;
    pass_f[13] = 1.0;
    pass_f[15] = 1.0;
    // camera_view = identity (16..32)
    pass_f[16] = 1.0;
    pass_f[21] = 1.0;
    pass_f[26] = 1.0;
    pass_f[31] = 1.0;
    pass_f[32] = 1.0;
    let pass_bytes: Vec<u8> = pass_f.iter().flat_map(|f| f.to_le_bytes()).collect();

    // DrawCallUniforms: zbias=0.0, premult=0.0, pad0, pad1
    let call_f = [0.0f32; 4];
    let call_bytes: Vec<u8> = call_f.iter().flat_map(|f| f.to_le_bytes()).collect();

    // DrawListUniforms: view_transform=I (16), view_clip=[0,0,1024,600] (4), view_shift=[0,0] (2), pad (2)
    let mut list_f = [0.0f32; 24];
    list_f[0] = 1.0;
    list_f[5] = 1.0;
    list_f[10] = 1.0;
    list_f[15] = 1.0;
    list_f[16] = 0.0;
    list_f[17] = 0.0;
    list_f[18] = 1024.0;
    list_f[19] = 600.0;
    let list_bytes: Vec<u8> = list_f.iter().flat_map(|f| f.to_le_bytes()).collect();

    let mut blocks: [&[u8]; block::COUNT] = [&[]; block::COUNT];
    blocks[block::PASS as usize] = &pass_bytes;
    blocks[block::DRAW_CALL as usize] = &call_bytes;
    blocks[block::DRAW_LIST as usize] = &list_bytes;

    let copies = bin.bank_copies();
    let mut bank = bin.pack_bank(&copies, &blocks, &[]).unwrap();
    // Fill viewport prefix cbuf0[0..32]: scale=[512, -300, 0.5, 0], offset=[512, 300, 0.5, 0]
    let vp_words: [f32; 8] = [512.0, -300.0, 0.5, 0.0, 512.0, 300.0, 0.5, 0.0];
    for (i, w) in vp_words.iter().enumerate() {
        bank[i * 4..i * 4 + 4].copy_from_slice(&w.to_le_bytes());
    }
    if bank.len() % 16 != 0 {
        bank.resize(bank.len().next_multiple_of(16), 0);
    }

    // Geometry vertex 0 = [0, 0], vertex 1 = [1, 0], vertex 2 = [1, 1], vertex 3 = [0, 1]
    // Instance row: rect_pos=[32, 119], rect_size=[180, 48], draw_clip=[0, 0, 1024, 600], draw_depth=0.5
    let mut inst_f = [0.0f32; 9];
    for field in &bin.instance {
        let data: &[f32] = match field.name.to_string().as_str() {
            "rect_pos" => &[32., 119.], "rect_size" => &[180., 48.],
            "draw_clip" => &[0., 0., 1024., 600.], "draw_depth" => &[0.5],
            name => panic!("unexpected instance field {name}"),
        };
        let start = field.offset as usize;
        inst_f[start..start + data.len()].copy_from_slice(data);
    }
    let geom_verts: [[f32; 2]; 4] = [[0.0, 0.0], [1.0, 0.0], [1.0, 1.0], [0.0, 1.0]];

    for gv in geom_verts {
        let attrs = [[gv[0], gv[1], 0.0, 1.0], inst_f[..4].try_into().unwrap(),
            inst_f[4..8].try_into().unwrap(), [inst_f[8], 0.0, 0.0, 1.0]];
        let pos = emulate(&v_dec, bin.vertex.work_reg_count, &bank, &attrs, &[]);
        let x = 32.0 + gv[0] * 180.0;
        let y = 119.0 + gv[1] * 48.0;
        let expected = [(x * pass_f[0] - 1.0) * 512.0 + 512.0,
            (y * pass_f[5] + 1.0) * -300.0 + 300.0, 0.5 * 0.001 * 0.5 + 0.5, 1.0];
        assert_eq!(pos, expected.map(f32::to_bits), "vertex {gv:?}");
    }
}

fn emulate(
    code: &[(usize, BundleTag, Bundle)],
    work_regs: u8,
    bank: &[u8],
    attrs: &[[f32; 4]],
    varyings: &[[f32; 4]],
) -> [u32; 4] {
    emulate_full(code, work_regs, bank, attrs, varyings, &[]).0
}

/// What `emulate_full` returns for a fragment that ran into a discard.
const DISCARDED: [u32; 4] = [u32::MAX; 4];

/// Full Midgard v5 host emulator supporting `Bits32`, `Bits16`, `half`/`rep_low`/`rep_high`,
/// `DestOverride::{Lower, Upper}`, `LD_VARY_16`, `ST_VARY_16`, `writeout_from_f16`, and
/// capturing vertex-stored varying slots (with optional hardware `16F` format quantization).
/// The tile buffer stalls every first writeout: the shader ends at the second one, which must
/// leave every register as the first did.
fn emulate_full(
    code: &[(usize, BundleTag, Bundle)],
    work_regs: u8,
    bank: &[u8],
    attrs: &[[f32; 4]],
    varyings: &[[f32; 4]],
    varying_is_f16: &[bool],
) -> ([u32; 4], Vec<[f32; 4]>) {
    // One pixel has no neighbours, so derivatives are zero, as are unbound textures.
    emulate_textured(code, work_regs, bank, attrs, varyings, varying_is_f16, &|_, _| [0.0; 4])
}

/// [`emulate_full`] where `texel` answers samples and derivatives from the bundle and its input.
fn emulate_textured(
    code: &[(usize, BundleTag, Bundle)],
    work_regs: u8,
    bank: &[u8],
    attrs: &[[f32; 4]],
    varyings: &[[f32; 4]],
    varying_is_f16: &[bool],
    texel: &dyn Fn(&TexBundle, [f32; 4]) -> [f32; 4],
) -> ([u32; 4], Vec<[f32; 4]>) {
    let mut regs = [[0u32; 4]; 32];
    let mut r27_valid = false;
    let mut out_pos = [f32::NAN.to_bits(); 4];
    let mut stored_varyings: Vec<[f32; 4]> = vec![[0.0; 4]; 16];

    #[inline]
    fn get_h16(reg: &[u32; 4], h: usize) -> u16 {
        ((reg[h / 2] >> ((h & 1) * 16)) & 0xFFFF) as u16
    }
    #[inline]
    fn set_h16(reg: &mut [u32; 4], h: usize, val: u16) {
        let shift = (h & 1) * 16;
        reg[h / 2] = (reg[h / 2] & !(0xFFFFu32 << shift)) | (u32::from(val) << shift);
    }

    let mut stalled: Option<[[u32; 4]; 32]> = None;
    let mut pc = 0;
    while pc < code.len() {
        let bi = pc;
        let (off, tag, bundle) = &code[pc];
        pc += 1;
        match bundle {
            Bundle::Ldst(l) => {
                for w in [l.op0, l.op1] {
                    match w.op {
                        LdstOp::Nop => {}
                        LdstOp::LdUboInt4 => {
                            assert!(w.reg < work_regs, "LD_UBO reg {} >= work_reg_count {}", w.reg, work_regs);
                            let off = w.offset as usize;
                            for lane in 0..4 {
                                if (w.mask4 & (1 << lane)) != 0 {
                                    let src_l = w.swizzle.lane(lane as u8) as usize;
                                    let b = off + src_l * 4;
                                    let val = u32::from_le_bytes(bank[b..b + 4].try_into().unwrap());
                                    regs[w.reg as usize][lane] = val;
                                }
                            }
                        }
                        LdstOp::LdAttr32 | LdstOp::LdVary32 => {
                            assert!(w.reg < work_regs);
                            let v4 = if w.op == LdstOp::LdAttr32 { attrs } else { varyings }[w.index as usize];
                            for lane in 0..4 {
                                if (w.mask4 & (1 << lane)) != 0 {
                                    regs[w.reg as usize][lane] = v4[w.swizzle.lane(lane as u8) as usize].to_bits();
                                }
                            }
                        }
                        LdstOp::LdVary16 => {
                            assert!(w.reg < work_regs, "LD_VARY_16 reg {} >= work_reg_count {}", w.reg, work_regs);
                            let v4 = varyings[w.index as usize];
                            let w0 = u32::from(f32_to_f16(v4[0])) | (u32::from(f32_to_f16(v4[1])) << 16);
                            let w1 = u32::from(f32_to_f16(v4[2])) | (u32::from(f32_to_f16(v4[3])) << 16);
                            let src_words = [w0, w1, w0, w1];
                            for lane in 0..4 {
                                if (w.mask4 & (1 << lane)) != 0 {
                                    let sw = w.swizzle.lane(lane as u8) as usize;
                                    regs[w.reg as usize][lane] = src_words[sw];
                                }
                            }
                        }
                        LdstOp::StVary32 => {
                            assert_eq!(w.reg, reg::LDST_DATA, "ST_VARY reg must decode to r27");
                            assert!(r27_valid, "ST_VARY at bundle {bi} without immediately preceding r27 write!");
                            let slot = w.index as usize;
                            if slot >= stored_varyings.len() {
                                stored_varyings.resize(slot + 1, [0.0; 4]);
                            }
                            let quant_f16 = varying_is_f16.get(slot).copied().unwrap_or(false);
                            for lane in 0..4 {
                                if (w.mask4 & (1 << lane)) != 0 {
                                    let bits = regs[27][w.swizzle.lane(lane as u8) as usize];
                                    if slot == 0 {
                                        out_pos[lane] = bits;
                                    }
                                    let f = f32::from_bits(bits);
                                    stored_varyings[slot][lane] = if quant_f16 { f16_to_f32(f32_to_f16(f)) } else { f };
                                }
                            }
                        }
                        LdstOp::StVary16 => {
                            assert_eq!(w.reg, reg::LDST_DATA, "ST_VARY_16 reg must decode to r27");
                            assert!(r27_valid, "ST_VARY_16 at bundle {bi} without immediately preceding r27 write!");
                            let slot = w.index as usize;
                            if slot >= stored_varyings.len() {
                                stored_varyings.resize(slot + 1, [0.0; 4]);
                            }
                            for word_idx in 0..2usize {
                                if (w.mask4 & (1 << word_idx)) != 0 {
                                    let word = regs[27][w.swizzle.lane(word_idx as u8) as usize];
                                    stored_varyings[slot][word_idx * 2] = f16_to_f32((word & 0xFFFF) as u16);
                                    stored_varyings[slot][word_idx * 2 + 1] = f16_to_f32((word >> 16) as u16);
                                }
                            }
                        }
                        other => panic!("unexpected ldst op {other:?}"),
                    }
                }
                r27_valid = false;
            }
            Bundle::Alu(a) => {
                let mut wrote_r27 = false;
                let c = a.inline_const.unwrap_or([0; 4]);
                let pre_regs = regs;
                let mut pipe_r24 = [0u32; 4];
                for alu in [a.vmul, a.vadd, a.vlut].into_iter().flatten() {
                    assert!(alu.mod1.is_valid() && alu.mod2.is_valid(), "invalid rep_low&&rep_high at bundle {bi}");
                    if alu.unit == AluUnit::Vlut {
                        assert_ne!(alu.src1, reg::UNUSED, "VLUT src1 must not be 31 at bundle {bi}");
                        assert_eq!(alu.reg_mode, RegMode::Bits32, "VLUT must be Bits32 at bundle {bi}");
                        assert_eq!(alu.dest_override, DestOverride::None, "VLUT cannot narrow at bundle {bi}");
                    }
                    if alu.reg_mode == RegMode::Bits16 {
                        assert!(!alu.mod1.half && !alu.mod2.half, "half=1 forbidden in Bits16 at bundle {bi}");
                        assert_eq!(alu.dest_override, DestOverride::None, "dest_override forbidden in Bits16 at bundle {bi}");
                    }
                    if alu.src1 < 16 { assert!(alu.src1 < work_regs); }
                    if alu.src2 < 16 { assert!(alu.src2 < work_regs); }
                    assert!(alu.src1 != 27 && alu.src2 != 27, "ALU reads r27 at bundle {bi}!");
                    if alu.dst < 16 { assert!(alu.dst < work_regs); }
                    if alu.dst == 27 { wrote_r27 = true; }

                    let src_vec = |r: u8| -> [u32; 4] {
                        if r == reg::INLINE_CONST {
                            c
                        } else if r == reg::PIPE_VMUL {
                            pipe_r24
                        } else {
                            pre_regs[r as usize]
                        }
                    };
                    let apply_fmod = |mut f: f32, m: SrcMod| -> f32 {
                        if m.abs { f = f.abs(); }
                        if m.neg { f = -f; }
                        f
                    };
                    let apply_out = |f: f32, o: OutMod| -> f32 {
                        match o {
                            OutMod::None => f,
                            OutMod::ClampPos => f.max(0.0),
                            OutMod::ClampM1_1 => f.clamp(-1.0, 1.0),
                            OutMod::Clamp0_1 => f.clamp(0.0, 1.0),
                        }
                    };
                    let mut next_dst = if alu.dst == reg::PIPE_VMUL && alu.unit == AluUnit::Vmul {
                        pipe_r24
                    } else {
                        regs[alu.dst as usize]
                    };

                    if alu.reg_mode == RegMode::Bits16 {
                        let v1 = src_vec(alu.src1);
                        let v2 = src_vec(alu.src2);
                        for out_l in 0..8usize {
                            if (alu.mask.0 >> out_l) & 1 == 0 {
                                continue;
                            }
                            let h_of = |v: &[u32; 4], sw: Swizzle, m: SrcMod| -> u16 {
                                let src_half = if m.rep_low {
                                    0usize
                                } else if m.rep_high {
                                    1usize
                                } else {
                                    out_l >> 2
                                };
                                let h_idx = src_half * 4 + sw.lane((out_l & 3) as u8) as usize;
                                get_h16(v, h_idx)
                            };
                            let b1 = h_of(&v1, alu.swizzle1, alu.mod1);
                            let b2 = h_of(&v2, alu.swizzle2, alu.mod2);
                            let f1 = apply_fmod(f16_to_f32(b1), alu.mod1);
                            let f2 = apply_fmod(f16_to_f32(b2), alu.mod2);
                            let res16: u16 = match alu.op {
                                AluOp::Fmov => f32_to_f16(apply_out(f2, alu.outmod)),
                                AluOp::Fadd => f32_to_f16(apply_out(f1 + f2, alu.outmod)),
                                AluOp::Fmul => f32_to_f16(apply_out(f1 * f2, alu.outmod)),
                                AluOp::Fmin => f32_to_f16(apply_out(f1.min(f2), alu.outmod)),
                                AluOp::Fmax => f32_to_f16(apply_out(f1.max(f2), alu.outmod)),
                                AluOp::Imov => b2,
                                AluOp::Iand => b1 & b2,
                                AluOp::Ior => b1 | b2,
                                AluOp::Ixor => b1 ^ b2,
                                AluOp::Inot => !(b1 & b2),
                                other => panic!("unhandled Bits16 alu op {other:?} at bundle {bi}"),
                            };
                            set_h16(&mut next_dst, out_l, res16);
                        }
                    } else {
                        let v1 = src_vec(alu.src1);
                        let v2 = src_vec(alu.src2);
                        for lane in 0..4usize {
                            if (alu.mask.0 & (0x03 << (lane * 2))) == 0 {
                                continue;
                            }
                            let read32 = |v: &[u32; 4], sw: Swizzle, m: SrcMod| -> u32 {
                                let sl = sw.lane(lane as u8) as usize;
                                if m.half {
                                    let h_idx = usize::from(m.widen_upper()) * 4 + sl;
                                    f16_to_f32(get_h16(v, h_idx)).to_bits()
                                } else {
                                    v[sl]
                                }
                            };
                            let b1 = read32(&v1, alu.swizzle1, alu.mod1);
                            let b2 = read32(&v2, alu.swizzle2, alu.mod2);
                            let f1 = apply_fmod(f32::from_bits(b1), alu.mod1);
                            let f2 = apply_fmod(f32::from_bits(b2), alu.mod2);
                            let res_bits = match alu.op {
                                AluOp::Ushr => b1 >> (b2 & 31),
                                AluOp::Ishl => b1 << (b2 & 31),
                                AluOp::Fmov => apply_out(f2, alu.outmod).to_bits(),
                                AluOp::Fadd => apply_out(f1 + f2, alu.outmod).to_bits(),
                                AluOp::Fmul => apply_out(f1 * f2, alu.outmod).to_bits(),
                                AluOp::Fmin => apply_out(f1.min(f2), alu.outmod).to_bits(),
                                AluOp::Fmax => apply_out(f1.max(f2), alu.outmod).to_bits(),
                                AluOp::Frcp => apply_out(1.0f32 / f2, alu.outmod).to_bits(),
                                AluOp::Frsqrt => apply_out(1.0f32 / f2.sqrt(), alu.outmod).to_bits(),
                                AluOp::Fsqrt => apply_out(f2.sqrt(), alu.outmod).to_bits(),
                                AluOp::Fexp2 => apply_out(f2.exp2(), alu.outmod).to_bits(),
                                AluOp::Flog2 => apply_out(f2.log2(), alu.outmod).to_bits(),
                                AluOp::Ffloor => apply_out(f1.floor(), alu.outmod).to_bits(),
                                AluOp::Fceil => apply_out(f1.ceil(), alu.outmod).to_bits(),
                                AluOp::Fround => apply_out(f1.round(), alu.outmod).to_bits(),
                                AluOp::Ftrunc => apply_out(f1.trunc(), alu.outmod).to_bits(),
                                AluOp::Fsin => apply_out((f1 * std::f32::consts::PI).sin(), alu.outmod).to_bits(),
                                AluOp::Fcos => apply_out((f1 * std::f32::consts::PI).cos(), alu.outmod).to_bits(),
                                AluOp::F2i => (f1 as i32) as u32,
                                AluOp::F2u => f1 as u32,
                                AluOp::I2f => apply_out((b1 as i32) as f32, alu.outmod).to_bits(),
                                AluOp::U2f => apply_out(b1 as f32, alu.outmod).to_bits(),
                                AluOp::Flt => 0u32.wrapping_sub((f1 < f2) as u32),
                                AluOp::Fle => 0u32.wrapping_sub((f1 <= f2) as u32),
                                AluOp::Feq => 0u32.wrapping_sub((f1 == f2) as u32),
                                AluOp::Fne => 0u32.wrapping_sub((f1 != f2) as u32),
                                AluOp::Ieq => 0u32.wrapping_sub((b1 == b2) as u32),
                                AluOp::Ine => 0u32.wrapping_sub((b1 != b2) as u32),
                                AluOp::Ult => 0u32.wrapping_sub((b1 < b2) as u32),
                                AluOp::Iand => b1 & b2,
                                AluOp::Ior => b1 | b2,
                                AluOp::Ixor => b1 ^ b2,
                                AluOp::Inot => !(b1 & b2),
                                AluOp::Imov => b2,
                                AluOp::Iadd => b1.wrapping_add(b2),
                                AluOp::Isub => b1.wrapping_sub(b2),
                                AluOp::Imul => b1.wrapping_mul(b2),
                                other => panic!("unhandled alu op {other:?} at bundle {bi}"),
                            };
                            match alu.dest_override {
                                DestOverride::None => next_dst[lane] = res_bits,
                                DestOverride::Lower => {
                                    set_h16(&mut next_dst, lane, f32_to_f16(f32::from_bits(res_bits)));
                                }
                                DestOverride::Upper => {
                                    set_h16(&mut next_dst, 4 + lane, f32_to_f16(f32::from_bits(res_bits)));
                                }
                            }
                        }
                    }
                    if alu.dst == reg::PIPE_VMUL && alu.unit == AluUnit::Vmul {
                        pipe_r24 = next_dst;
                    } else if alu.dst != reg::UNUSED {
                        regs[alu.dst as usize] = next_dst;
                    }
                }
                r27_valid = wrote_r27;
                if let Some(br) = a.branch {
                    let taken = match br.cond {
                        BranchCond::Always => true,
                        BranchCond::IfTrue => regs[reg::SELECT as usize][0] != 0,
                        BranchCond::IfFalse => regs[reg::SELECT as usize][0] == 0,
                    };
                    if taken {
                        let target = || {
                            let target = (*off + tag.byte_len()).checked_add_signed(br.offset as isize * 16).unwrap();
                            let pc = code.binary_search_by_key(&target, |(off, _, _)| *off).unwrap();
                            assert_eq!(code[pc].1, br.dest_tag);
                            pc
                        };
                        match br.op {
                            BranchOp::Jump => pc = target(),
                            BranchOp::WriteOut => {
                                if let Some(first) = stalled {
                                    assert_eq!(regs, first, "the repeated writeout changed a register");
                                    let [b, g, r, a] = regs[0];
                                    return ([r, g, b, a], stored_varyings);
                                }
                                stalled = Some(regs);
                                pc = target();
                                assert_eq!(pc, bi, "a stalled writeout must repeat its own bundle");
                            }
                            BranchOp::Discard => return (DISCARDED, stored_varyings),
                        }
                    }
                }
            }
            Bundle::Tex(t) => {
                assert!(!t.vertex_stage, "unexpected TEX in emulated vertex stage: {t:?}");
                let input = core::array::from_fn(|lane| f32::from_bits(regs[t.in_reg as usize][t.in_swizzle.lane(lane as u8) as usize]));
                let value = texel(t, input);
                for lane in (0..4).filter(|lane| t.out_mask4 & (1 << lane) != 0) {
                    regs[t.out_reg as usize][lane] = value[t.out_swizzle.lane(lane as u8) as usize].to_bits();
                }
            }
        }
    }
    (out_pos, stored_varyings)
}

/// Loads varying 1 into `r0` and writes it out in reverse, reading `src_reg`.
fn emulate_reversed_writeout(src_reg: u8) -> [u32; 4] {
    let load = Bundle::Ldst(LdstBundle::single(LdstWord::ld_vary(0, 1, 0xF, VaryInterp::Flat)));
    let copy = AluBundle { branch: None, ..AluBundle::writeout_from(1, Swizzle::XYZW) };
    let copy = AluBundle::single(VectorAlu { dst: 1, src2: 0, ..copy.vmul.unwrap() }, None);
    let mut write = AluBundle::writeout_from(1, Swizzle::BGRA);
    write.vmul.as_mut().unwrap().src2 = src_reg;
    let (first, bytes) = encode_bundles(&[load, Bundle::Alu(copy), Bundle::Alu(write)]);
    emulate(&decode_stream(first, &bytes).unwrap(), 2, &[], &[], &[[0.0; 4], [0.1, 0.2, 0.3, 0.4]])
}

#[test]
fn a_repeated_writeout_keeps_a_color_outside_r0() {
    assert_eq!(emulate_reversed_writeout(1).map(f32::from_bits), [0.1, 0.2, 0.3, 0.4]);
}

#[test]
#[should_panic(expected = "the repeated writeout changed a register")]
fn a_repeated_writeout_swaps_a_color_read_from_r0() {
    emulate_reversed_writeout(0);
}

/// Every placement of a color, in one register or scattered, whole or half, survives a repeated
/// writeout. Loads fill registers from `r0` up, so most of these start out with lanes in `r0`.
#[test]
fn packed_writeouts_repeat_for_every_color_placement() {
    let varyings = [[0.0; 4], [0.125, 0.25, 0.375, 0.5], [0.625, 0.75, 0.875, 1.0], [1.5, 2.5, 3.5, 4.5], [5.5, 6.5, 7.5, 8.5]];
    // Lane `4 * varying + lane` of the loaded varyings, or a missing output.
    let placements: [[Option<usize>; 4]; 8] = [
        [Some(0), Some(1), Some(2), Some(3)],
        [Some(2), Some(0), Some(3), Some(1)],
        [Some(1), Some(1), Some(1), Some(1)],
        [Some(0), Some(1), Some(2), None],
        [Some(4), Some(5), Some(6), Some(3)],
        [Some(7), Some(2), Some(5), Some(0)],
        [Some(0), Some(4), Some(8), Some(12)],
        [Some(13), Some(9), Some(6), Some(3)],
    ];
    // Bit k: varying k + 1 is `f16`.
    for halves in 0..16u8 {
        for loaded in 1..=4usize {
            for placement in placements.iter().filter(|p| p.iter().flatten().all(|&l| l < loaded * 4)) {
                let mut fs = MirProg::default();
                let mut lanes = Vec::new();
                for k in 0..loaded {
                    let prec = if halves & (1 << k) != 0 { MirPrecision::F16 } else { MirPrecision::F32 };
                    let dsts: [_; 4] = core::array::from_fn(|_| fs.vreg_with_prec(prec));
                    fs.push(MirOp::LoadVaryVec4 { dsts: dsts.map(Some), vary_index: k as u16 + 1, interp: VaryInterp::Flat, prec });
                    lanes.extend(dsts);
                }
                fs.push(MirOp::FragWriteOut { rgba: placement.map(|l| l.map(|l| lanes[l])) });
                let stage = pack_program(&fs).unwrap();
                let code = decode_stream(stage.first_tag, &stage.code_bytes).unwrap();
                let rgba = emulate(&code, stage.work_reg_count, &[], &[], &varyings).map(f32::from_bits);
                let expected = placement.map(|l| l.map_or(0.0, |l| varyings[l / 4 + 1][l % 4]));
                assert_eq!(rgba, expected, "halves={halves:#06b} loaded={loaded} {placement:?}");
                assert!(stage.work_reg_count <= 5, "{} work registers", stage.work_reg_count);
            }
        }
    }
}

/// A persistence layer as the scope draws it: a palette in `f16`, widened for the writeout.
const DSO_PHOSPHOR: &str = r#"{
    geom: shader.vertex_buffer(vec2f, nil)
    vertex_pos: shader.vertex_position(vec4f)
    fb0: shader.fragment_output(0, vec4f)
    stamp: shader.uniform(f32)
    now: shader.uniform(f32)
    ink: shader.uniform(vec4f)
    pos: shader.varying(vec2f)
    palette: fn(f: f16) -> vec3h {
        let cold = vec3h(0.18h, 0.48h, 0.98h)
        let hot = vec3h(1.0h, 0.49h, 0.16h)
        return mix(cold, hot, f)
    }
    vertex: fn() {
        self.pos = self.geom
        self.vertex_pos = vec4f(self.geom.x, self.geom.y, 0.0, 1.0)
    }
    fragment: fn() {
        let age = max(0.0, self.now - self.stamp)
        let alpha = f16(self.ink.w * exp2(-age / 0.5))
        let color = self.palette(f16(self.pos.x)) * alpha
        self.fb0 = vec4f(f32(color.x), f32(color.y), f32(color.z), f32(alpha))
    }
}"#;

/// The scope's trace shaders give the same pixel when the tile buffer stalls their writeout.
#[test]
fn dso_trace_shaders_survive_a_repeated_writeout() {
    let pixel = |shader: &str, varying: &dyn Fn(&MaliVarying) -> [f32; 4]| {
        let (bin, _) = compile_splash_mali(shader).unwrap();
        let mut bank = vec![0u8; bin.cbuf0_bytes.next_multiple_of(16) as usize];
        for u in &bin.uniforms {
            let values: &[f32] = match u.name.to_string().as_str() {
                "stroke_width" => &[2.0],
                "glow_gain" => &[0.5],
                "stamp" => &[1.0],
                "now" => &[1.5],
                "ink" => &[0.0, 0.0, 0.0, 0.5],
                other => panic!("unexpected uniform {other}"),
            };
            for (dst, v) in bank[u.offset as usize..].chunks_exact_mut(4).zip(values) {
                dst.copy_from_slice(&v.to_le_bytes());
            }
        }
        let mut varyings = vec![[0.0; 4]; bin.varyings.len() + 1];
        for v in &bin.varyings { varyings[v.slot as usize] = varying(v); }
        let code = decode_stream(bin.fragment.first_tag, &bin.fragment.code_bytes).unwrap();
        emulate(&code, bin.fragment.work_reg_count, &bank, &[], &varyings).map(f32::from_bits)
    };
    let near = |got: [f32; 4], want: [f32; 4]| {
        assert!(got.iter().zip(want).all(|(a, b)| (a - b).abs() < 2e-3), "{got:?} != {want:?}");
    };
    // At the segment's start the core is opaque and the ripple is 0.95.
    let stroke = pixel(DSO_STROKE, &|v| if v.interp == VaryInterp::Flat { [0.25, 0.5, 0.75, 1.0] } else { [0.0; 4] });
    near(stroke, [0.2375, 0.475, 0.7125, 0.95]);
    near(pixel(DSO_PHOSPHOR, &|_| [0.0; 4]), [0.045, 0.12, 0.245, 0.25]);
    near(pixel(DSO_PHOSPHOR, &|_| [1.0; 4]), [0.25, 0.1225, 0.04, 0.25]);
}

#[test]
fn dead_varying_eliminates_unused_world() {
    let (quad, _) = compile_splash_mali(DRAW_QUAD).unwrap();
    assert_eq!(quad.varyings.len(), 1);
    assert_eq!((quad.varyings[0].slot, quad.varyings[0].lanes), (1, 2));
    assert_eq!(quad.varying_stride_bytes(), 8);
    assert!(quad.vertex.work_reg_count <= 4);
    let code = decode_stream(quad.vertex.first_tag, &quad.vertex.code_bytes).unwrap();
    let mut stores = Vec::new();
    for (_,_,b) in code {
        if let Bundle::Ldst(l) = b {
            for w in [l.op0,l.op1] {
                if w.op == LdstOp::StVary32 { stores.push((w.index,w.mask4)); }
            }
        }
    }
    stores.sort();
    assert_eq!(stores, [(0, 15), (1, 3)]);
    let (color, _) = compile_splash_mali(DRAW_COLOR).unwrap();
    assert_eq!(color.varyings.len(), 1);
    let v = color.varyings[0];
    assert_eq!((v.slot, v.lanes, v.interp), (1,4,VaryInterp::Flat));
}

#[test]
fn pack_bank_into_matches_pack_bank_exact() {
    let (bin, _) = compile_splash_mali(DRAW_TEXT).unwrap();
    let copies = bin.bank_copies();
    assert!(!copies.is_empty());
    let data: Vec<u8> = (0..256).map(|i| (i as u8).wrapping_add(17)).collect();
    let blocks = [data.as_slice(); block::COUNT];
    let tex = [[35., 79.]];
    let expected = bin.pack_bank(&copies, &blocks, &tex).unwrap();
    let n = bin.cbuf0_bytes as usize;
    let mut bytes = vec![0xCD; n+3];
    assert_eq!(bin.pack_bank_into(&copies, &blocks, &tex, &mut bytes).unwrap(), n);
    assert_eq!(&bytes[..n], expected);
    assert_eq!(&bytes[n..], &[0xCD; 3]);
    assert_eq!(&bytes[..32], &[0;32]);
    for c in copies.iter() {
        assert_eq!(&bytes[c.dst as usize..][..c.bytes as usize], &data[c.src as usize..][..c.bytes as usize]);
    }
    let off = bin.textures[0].size_offset.unwrap() as usize;
    assert_eq!(&bytes[off..off+4], &35f32.to_le_bytes());
    assert_eq!(&bytes[off+4..off+8], &79f32.to_le_bytes());
    assert!(bin.pack_bank_into(&copies, &blocks, &tex, &mut bytes[..n-1]).is_err());
    assert!(bin.pack_bank_into(&copies, &[], &tex, &mut bytes).is_err());
}

const SLIDER_FLAT_GRADIENTS: &str = r#"{
    geom: shader.vertex_buffer(vec2f, nil)
    vertex_pos: shader.vertex_position(vec4f)
    fb0: shader.fragment_output(0, vec4f)
    pos: shader.varying(vec2f)
    color: shader.uniform(vec4f)
    color_hover: shader.uniform(vec4f)
    color_focus: shader.uniform(vec4f)
    color_drag: shader.uniform(vec4f)
    color_disabled: shader.uniform(vec4f)
    color_2: shader.uniform(vec4f)
    color_2_hover: shader.uniform(vec4f)
    color_2_focus: shader.uniform(vec4f)
    color_2_drag: shader.uniform(vec4f)
    color_2_disabled: shader.uniform(vec4f)
    border_color: shader.uniform(vec4f)
    border_color_hover: shader.uniform(vec4f)
    border_color_focus: shader.uniform(vec4f)
    border_color_drag: shader.uniform(vec4f)
    border_color_disabled: shader.uniform(vec4f)
    border_color_2: shader.uniform(vec4f)
    border_color_2_hover: shader.uniform(vec4f)
    border_color_2_focus: shader.uniform(vec4f)
    border_color_2_drag: shader.uniform(vec4f)
    border_color_2_disabled: shader.uniform(vec4f)
    handle_color: shader.uniform(vec4f)
    handle_color_hover: shader.uniform(vec4f)
    handle_color_focus: shader.uniform(vec4f)
    handle_color_drag: shader.uniform(vec4f)
    handle_color_disabled: shader.uniform(vec4f)
    handle_color_2: shader.uniform(vec4f)
    handle_color_2_hover: shader.uniform(vec4f)
    handle_color_2_focus: shader.uniform(vec4f)
    handle_color_2_drag: shader.uniform(vec4f)
    handle_color_2_disabled: shader.uniform(vec4f)
    gradient_fill_horizontal: shader.uniform(f32)
    gradient_border_horizontal: shader.uniform(f32)
    color_dither: shader.uniform(f32)
    material: shader.uniform(f32)
    focus: shader.uniform(f32)
    hover: shader.uniform(f32)
    drag: shader.uniform(f32)
    disabled: shader.uniform(f32)
    vertex: fn() {
        self.pos = self.geom
        self.vertex_pos = vec4f(self.geom.x, self.geom.y, 0.0, 1.0)
    }
    fragment: fn() {
        let mut color_fill = self.color
        let mut color_fill_hover = self.color_hover
        let mut color_fill_focus = self.color_focus
        let mut color_fill_drag = self.color_drag
        let mut color_fill_disabled = self.color_disabled
        let mut color_stroke = self.border_color
        let mut color_stroke_hover = self.border_color_hover
        let mut color_stroke_focus = self.border_color_focus
        let mut color_stroke_drag = self.border_color_drag
        let mut color_stroke_disabled = self.border_color_disabled
        let mut border_color_2 = self.border_color
        let mut border_color_2_hover = self.border_color_hover
        let mut border_color_2_focus = self.border_color_focus
        let mut border_color_2_drag = self.border_color_drag
        let mut border_color_2_disabled = self.border_color_disabled
        let mut handle_fill = self.handle_color
        let mut handle_fill_hover = self.handle_color_hover
        let mut handle_fill_focus = self.handle_color_focus
        let mut handle_fill_drag = self.handle_color_drag
        let mut handle_fill_disabled = self.handle_color_disabled
        let mut handle_stroke = self.border_color
        let mut handle_stroke_hover = self.border_color_hover
        let mut handle_stroke_drag = self.border_color_drag
        let mut handle_stroke_disabled = self.border_color_disabled

        // Compute adjusted y position for gradients
        let pos_y_adj = self.pos.y

        if self.color_2.x > -0.5 {
            let dither = fract(sin(dot(self.pos, vec2f(12.9898, 78.233))) * 43758.5453) * 0.04 * self.color_dither
            let gfx = self.pos.x + dither
            let gfy = pos_y_adj + dither
            let gradient_fill = vec2f(gfx, gfy)
            let dir = if self.gradient_fill_horizontal > 0.5 gradient_fill.x else gradient_fill.y
            color_fill = mix(self.color, self.color_2, dir)
            color_fill_hover = mix(self.color_hover, self.color_2_hover, dir)
            color_fill_focus = mix(self.color_focus, self.color_2_focus, dir)
            color_fill_drag = mix(self.color_drag, self.color_2_drag, dir)
            color_fill_disabled = mix(self.color_disabled, self.color_2_disabled, dir)
        }

        if self.border_color_2.x > -0.5 {
            let dither = fract(sin(dot(self.pos, vec2f(12.9898, 78.233))) * 43758.5453) * 0.04 * self.color_dither
            let gbx = self.pos.x + dither
            let gby = pos_y_adj + dither
            let gradient_border = vec2f(gbx, gby)
            let dir = if self.gradient_border_horizontal > 0.5 gradient_border.x else gradient_border.y
            color_stroke = mix(self.border_color, self.border_color_2, dir)
            color_stroke_hover = mix(self.border_color_hover, self.border_color_2_hover, dir)
            color_stroke_focus = mix(self.border_color_focus, self.border_color_2_focus, dir)
            color_stroke_drag = mix(self.border_color_drag, self.border_color_2_drag, dir)
            color_stroke_disabled = mix(self.border_color_disabled, self.border_color_2_disabled, dir)
            border_color_2 = self.border_color_2
            border_color_2_hover = self.border_color_2_hover
            border_color_2_focus = self.border_color_2_focus
            border_color_2_drag = self.border_color_2_drag
            border_color_2_disabled = self.border_color_2_disabled
        }

        if self.handle_color_2.x > -0.5 {
            let dither = fract(sin(dot(self.pos, vec2f(12.9898, 78.233))) * 43758.5453) * 0.04 * self.color_dither
            let gfx = self.pos.x + dither
            let gfy = pos_y_adj + dither
            let gradient_fill = vec2f(gfx, gfy)
            let dir = if self.gradient_fill_horizontal > 0.5 gradient_fill.x else gradient_fill.y
            handle_fill = mix(self.handle_color, self.handle_color_2, dir)
            handle_fill_hover = mix(self.handle_color_hover, self.handle_color_2_hover, dir)
            handle_fill_focus = mix(self.handle_color_focus, self.handle_color_2_focus, dir)
            handle_fill_drag = mix(self.handle_color_drag, self.handle_color_2_drag, dir)
            handle_fill_disabled = mix(self.handle_color_disabled, self.handle_color_2_disabled, dir)
        }

        if self.border_color_2.x > -0.5 {
            let dither = fract(sin(dot(self.pos, vec2f(12.9898, 78.233))) * 43758.5453) * 0.04 * self.color_dither
            let gbx = self.pos.x + dither
            let gby = pos_y_adj + dither
            let gradient_border = vec2f(gbx, gby)
            let dir = if self.gradient_border_horizontal > 0.5 gradient_border.x else gradient_border.y
            handle_stroke = mix(self.border_color_2, self.border_color, dir)
            handle_stroke_hover = mix(self.border_color_2_hover, self.border_color_hover, dir)
            handle_stroke_drag = mix(self.border_color_2_drag, self.border_color_drag, dir)
            handle_stroke_disabled = mix(self.border_color_2_disabled, self.border_color_disabled, dir)
        }

        var fill = color_fill.mix(color_fill_focus, self.focus)
            .mix(color_fill_hover.mix(color_fill_drag, self.drag), self.hover)
            .mix(color_fill_disabled, self.disabled)
        if self.material > 0.5 {
            fill = sin(sin(sin(sin(fill))))
        }
        let stroke = color_stroke
            .mix(color_stroke_focus.mix(color_stroke_hover.mix(color_stroke_drag, self.drag), self.hover), self.focus)
            .mix(color_stroke_disabled, self.disabled)
        let ridge = border_color_2.mix(border_color_2_hover, self.hover)
            .mix(border_color_2_hover.mix(border_color_2_drag, self.drag), self.hover)
            .mix(border_color_2_disabled, self.disabled)
        var handle = handle_fill.mix(handle_fill_hover, self.hover)
            .mix(handle_fill_focus.mix(handle_fill_hover.mix(handle_fill_drag, self.drag), self.hover), self.focus)
            .mix(handle_fill_disabled, self.disabled)
        if self.material > 0.5 {
            handle = sin(sin(sin(sin(handle))))
        }
        let edge = handle_stroke.mix(handle_stroke_hover.mix(handle_stroke_drag, self.drag), self.hover)
            .mix(handle_stroke_disabled, self.disabled)
        self.fb0 = fill + stroke + ridge + handle + edge
    }
}"#;

#[test]
fn emulates_slider_flat_gradient_if_conversion_and_sinking_bit_exact() {
    let bin = with_splash_ir(SLIDER_FLAT_GRADIENTS, |output, vm| {
        let mut ir = output.ir.clone();
        let info = makepad_shader::shader_ir_draw::build_sass_entries(output, &mut ir, vm)?;
        let draw = makepad_os_mali_midgard::compile_draw(&ir, &info)?;
        let f = &draw.fragment;
        eprintln!("SliderFlat gradients FS: bundles={} work_regs={} peak={} bytes={}",
            f.bundle_count, f.work_reg_count, f.peak_live_lanes, f.code_bytes.len());
        assert!(f.peak_live_lanes <= 48 && f.work_reg_count <= 12);
        MaliDrawBinary::from_compiled(&draw, &info, output, vm)
    }).unwrap();
    let code = decode_stream(bin.fragment.first_tag, &bin.fragment.code_bytes).unwrap();
    assert_eq!(code.iter().filter(|(_,_,b)| matches!(b, Bundle::Alu(a)
        if a.branch.is_some_and(|br| br.op == BranchOp::Jump && br.cond != BranchCond::Always))).count(), 2);

    let sin = |x: f32| ((x * std::f32::consts::FRAC_1_PI) * std::f32::consts::PI).sin();
    let mix = |a: f32, b: f32, t: f32| a + (b-a)*t;
    let (hover, focus, drag, disabled) = (0.25, 0.375, 0.625, 0.125);
    for enabled in [false, true] {
        for horizontal in [false, true] {
            for material in [false, true] {
                let mut bank = vec![0; bin.cbuf0_bytes as usize];
                let color = |group: usize, state: usize, lane: usize| {
                    if group % 2 == 1 && state == 0 {
                        if enabled { [0.5, 0.25, 0.75, 1.0][lane] }
                        else { [-1.,99.,-99.,0.][lane] }
                    } else { (1 + group*17 + state*7 + lane*3) as f32 / 128. }
                };
                for u in &bin.uniforms {
                    let name = u.name.to_string();
                    let values = match name.as_str() {
                        "material" => vec![u8::from(material) as f32],
                        "gradient_border_horizontal" | "gradient_fill_horizontal" => vec![u8::from(horizontal) as f32],
                        "color_dither" => vec![0.75], "hover" => vec![hover], "focus" => vec![focus],
                        "drag" => vec![drag], "disabled" => vec![disabled],
                        _ => {
                            let (base, state) = ["_hover", "_focus", "_drag", "_disabled"].iter().enumerate()
                                .find_map(|(i, s)| name.strip_suffix(s).map(|n| (n,i+1))).unwrap_or((&name,0));
                            let g = ["color","color_2","border_color","border_color_2","handle_color","handle_color_2"]
                                .iter().position(|&n| n == base).unwrap();
                            (0..4).map(|l| color(g,state,l)).collect()
                        }
                    };
                    assert_eq!(u.words as usize, values.len());
                    for (dst, f) in bank[u.offset as usize..].chunks_exact_mut(4).zip(values) {
                        dst.copy_from_slice(&f.to_le_bytes());
                    }
                }
                for [x,y] in [[0.25,0.35],[0.73,0.62]] {
                    let noise = sin(x*12.9898 + y*78.233)*43758.5453;
                    let dir = (if horizontal { x } else { y }) + (noise-noise.floor())*0.04*0.75;
                    let expected = core::array::from_fn(|l| {
                        let grad = |g,s| if enabled { mix(color(g,s,l),color(g+1,s,l),dir) } else { color(g,s,l) };
                        let border = |s| color(if enabled { 3 } else { 2 }, s,l);
                        let edge = |s| if enabled { mix(color(3,s,l),color(2,s,l),dir) } else { color(2,s,l) };
                        let shade = |v| if material { sin(sin(sin(sin(v)))) } else { v };
                        let fill = shade(mix(mix(mix(grad(0,0),grad(0,2),focus),mix(grad(0,1),grad(0,3),drag),hover),grad(0,4),disabled));
                        let stroke = mix(mix(grad(2,0),mix(grad(2,2),mix(grad(2,1),grad(2,3),drag),hover),focus),grad(2,4),disabled);
                        let ridge = mix(mix(mix(border(0),border(1),hover),mix(border(1),border(3),drag),hover),border(4),disabled);
                        let handle = shade(mix(mix(mix(grad(4,0),grad(4,1),hover),mix(grad(4,2),mix(grad(4,1),grad(4,3),drag),hover),focus),grad(4,4),disabled));
                        let edge = mix(mix(edge(0),mix(edge(1),edge(3),drag),hover),edge(4),disabled);
                        (fill + stroke + ridge + handle + edge).to_bits()
                    });
                    let rgba = emulate(&code, bin.fragment.work_reg_count, &bank, &[], &[[0.;4],[x,y,0.,0.]]);
                    assert!(rgba.iter().all(|&b| f32::from_bits(b).is_finite()));
                    assert_eq!(rgba, expected, "enabled={enabled} horizontal={horizontal} material={material} pos={x},{y}");
                }
            }
        }
    }
}

#[test]
fn branch_compares_inline_or_between_registers_without_losing_live_masks() {
    for (op, threshold, modifier, shared, jump_if_zero) in [
        (AluOp::Flt, Some(0.5f32), SrcMod::NONE, false, true),
        (AluOp::Fle, Some(-0.0), SrcMod::NEG, false, true),
        (AluOp::Fle, Some(0.5), SrcMod::ABS, false, true),
        (AluOp::Flt, None, SrcMod::NONE, false, true),
        (AluOp::Flt, None, SrcMod::NONE, true, true),
        (AluOp::Flt, Some(0.5), SrcMod::NONE, true, false),
    ] {
        let mut p = MirProg { uses_discard: true, ..Default::default() };
        let [x, y, cond] = core::array::from_fn(|_| p.vreg());
        p.push(MirOp::LoadVaryVec4 {
            dsts: [Some(x), threshold.is_none().then_some(y), None, None],
            vary_index: 1, interp: VaryInterp::Flat, prec: MirPrecision::F32,
        });
        if let Some(t) = threshold { p.push(MirOp::Const { dst: y, bits: t.to_bits() }); }
        p.push(MirOp::Binary {
            op, dst: cond, a: y, b: x, mod_a: SrcMod::NONE, mod_b: modifier, outmod: OutMod::None,
        });
        let end = p.label();
        p.push(MirOp::BranchIf { cond, jump_if_zero, target: end });
        p.push(MirOp::Discard);
        p.push(MirOp::Label(end));
        p.push(MirOp::FragWriteOut { rgba: [Some(if shared { cond } else { x }), None, None, None] });
        let stage = pack_program(&p).unwrap();
        let code = decode_stream(stage.first_tag, &stage.code_bytes).unwrap();
        let (tag, branch) = code.iter().find_map(|(_, tag, b)| match b {
            Bundle::Alu(a) if a.branch.is_some_and(|br| br.op == BranchOp::Jump) => Some((*tag, a)),
            _ => None,
        }).unwrap();
        let cmp = branch.vadd.unwrap();
        assert_eq!((cmp.dst, cmp.mask), (reg::SELECT, WriteMask::XYZW));
        assert_eq!(branch.branch.unwrap().cond, BranchCond::IfFalse);
        if shared {
            assert_eq!(cmp.op, if jump_if_zero { AluOp::Ine } else { AluOp::Ieq });
        } else {
            assert_eq!(cmp.op, op);
            assert_eq!(tag, if threshold.is_some() { BundleTag::Alu12 } else { BundleTag::Alu8 });
            assert_eq!(branch.inline_const.map(|c| c[0]), threshold.map(|t| (-t).to_bits()));
        }
        for value in [-1.0f32, -0.5, -0.0, 0.0, 0.5, 1.0, f32::INFINITY, f32::NAN] {
            let b = if modifier.abs { value.abs() } else if modifier.neg { -value } else { value };
            let a = threshold.unwrap_or(0.5);
            let yes = if op == AluOp::Flt { a < b } else { a <= b };
            let result = emulate(&code, stage.work_reg_count, &[], &[], &[[0.0; 4], [value, a, 0.0, 0.0]]);
            if yes == jump_if_zero {
                assert_eq!(result, DISCARDED);
            } else {
                let expected = if shared { if yes { u32::MAX } else { 0 } } else { value.to_bits() };
                assert_eq!(result, [expected, 0, 0, 0]);
            }
        }
    }
}

#[test]
fn half_step_uses_the_bit_pattern_of_half_one() {
    let (bin, _) = compile_splash_mali(r#"{
        geom: shader.vertex_buffer(vec2f, nil)
        vertex_pos: shader.vertex_position(vec4f)
        fb0: shader.fragment_output(0, vec4f)
        uv: shader.varying(vec2f)
        vertex: fn() {
            self.uv = self.geom
            self.vertex_pos = vec4f(self.geom, 0.0, 1.0)
        }
        fragment: fn() {
            let a = step(f16(0.5), f16(self.uv.x))
            self.fb0 = vec4f(f32(a))
        }
    }"#).unwrap();
    let code = decode_stream(bin.fragment.first_tag, &bin.fragment.code_bytes).unwrap();
    assert!(code.iter().any(|(_, _, b)| matches!(b, Bundle::Alu(a)
        if [a.vmul, a.vadd].into_iter().flatten().any(|op| op.op == AluOp::Iand && op.reg_mode == RegMode::Bits16))));
    for (x, expected) in [(0.25, 0.0), (0.5, 1.0), (0.75, 1.0)] {
        let varyings = [[0.0; 4], [x, 0.0, 0.0, 0.0]];
        let got = emulate(&code, bin.fragment.work_reg_count, &[], &[], &varyings);
        assert_eq!(got.map(f32::from_bits), [expected; 4]);
    }
}

#[test]
fn masked_half_selections_keep_all_four_comparison_lanes() {
    let mut p = MirProg::default();
    let inputs: [_; 4] = std::array::from_fn(|_| p.vreg());
    p.push(MirOp::LoadVaryVec4 {
        dsts: inputs.map(Some), vary_index: 1, interp: VaryInterp::Flat, prec: MirPrecision::F32,
    });
    let edge = p.vreg();
    p.push(MirOp::Const { dst: edge, bits: 0.0f32.to_bits() });
    let masks = inputs.map(|a| {
        let dst = p.vreg();
        p.push(MirOp::Binary { op: AluOp::Flt, dst, a, b: edge,
            mod_a: SrcMod::NONE, mod_b: SrcMod::NONE, outmod: OutMod::None });
        dst
    });
    let yes = [-1.25f32, 0.75, 2.0, 0.625];
    let no = [0.125f32, -2.0, 0.0, 0.375];
    let mut constants = |values: [f32; 4]| values.map(|x| {
        let dst = p.vreg_with_prec(MirPrecision::F16);
        p.push(MirOp::Const { dst, bits: x.to_bits() });
        dst
    });
    let (a, b) = (constants(yes), constants(no));
    let rgba = std::array::from_fn(|i| {
        let dst = p.vreg_with_prec(MirPrecision::F16);
        p.push(MirOp::Select { dst, cond: masks[i], a: a[i], b: b[i] });
        Some(dst)
    });
    p.push(MirOp::FragWriteOut { rgba });
    let shader = pack_program(&p).unwrap();
    let code = decode_stream(shader.first_tag, &shader.code_bytes).unwrap();
    for mask in 0..16 {
        let v: [f32; 4] = std::array::from_fn(|i| if mask & (1 << i) != 0 { -1.0 } else { 1.0 });
        let result = emulate(&code, shader.work_reg_count, &[], &[], &[[0.; 4], v]);
        let expected = [0, 1, 2, 3].map(|i| if v[i] < 0. { yes[i] } else { no[i] });
        assert_eq!(result, expected.map(f32::to_bits), "half select {mask:04b}");
    }
}

#[test]
fn scaled_offsets_share_one_literal_vector_across_both_units() {
    for prec in [MirPrecision::F32, MirPrecision::F16] {
        let mut p = MirProg::default();
        let inputs: [_; 4] = std::array::from_fn(|_| p.vreg_with_prec(prec));
        p.push(MirOp::LoadVaryVec4 {
            dsts: inputs.map(Some), vary_index: 1, interp: VaryInterp::Flat, prec,
        });
        let scales = [2.0f32, 0.5, 2.0, 0.5];
        let offsets = [3.0f32, 3.0, 0.25, 0.25];
        let rgba = std::array::from_fn(|i| {
            let product = p.vreg_with_prec(prec);
            p.push(MirOp::BinaryImm {
                op: AluOp::Fmul, dst: product, a: inputs[i], mod_a: SrcMod::NONE,
                imm_bits: scales[i].to_bits(), outmod: OutMod::None,
            });
            let dst = p.vreg_with_prec(prec);
            p.push(MirOp::BinaryImm {
                op: AluOp::Fadd, dst, a: product, mod_a: SrcMod::NONE,
                imm_bits: offsets[i].to_bits(), outmod: OutMod::None,
            });
            Some(dst)
        });
        p.push(MirOp::FragWriteOut { rgba });
        let shader = pack_program(&p).unwrap();
        let code = decode_stream(shader.first_tag, &shader.code_bytes).unwrap();
        let mut lanes = 0;
        for (_, _, bundle) in &code {
            let Bundle::Alu(a) = bundle else { continue };
            let (Some(mul), Some(add)) = (a.vmul, a.vadd) else { continue };
            if mul.dst != reg::PIPE_VMUL { continue; }
            assert_eq!(add.src1, reg::PIPE_VMUL);
            assert_eq!((mul.src2, add.src2), (reg::INLINE_CONST, reg::INLINE_CONST));
            assert_eq!(mul.mask, add.mask);
            lanes += if prec == MirPrecision::F16 { mul.mask.0.count_ones() } else { mul.mask.to_mask4().count_ones() };
        }
        assert_eq!(lanes, 4);
        for data in [[0.25f32, -0.5, 0.75, 1.0], [-4.0, 0.25, 2.0, 0.0]] {
            let expected = std::array::from_fn(|i| data[i] * scales[i] + offsets[i]);
            let got = emulate(&code, shader.work_reg_count, &[], &[], &[[0.0; 4], data]);
            assert_eq!(got.map(f32::from_bits), expected);
        }
    }
}

#[test]
fn mutable_branch_assignments_read_every_lane_before_writing() {
    let source = r#"{
        geom: shader.vertex_buffer(vec2f, nil)
        vertex_pos: shader.vertex_position(vec4f)
        fb0: shader.fragment_output(0, vec4f)
        uv: shader.varying(vec2f)
        vertex: fn() {
            self.uv = self.geom
            self.vertex_pos = vec4f(self.geom, 0.0, 1.0)
        }
        fragment: fn() {
            var v = self.uv
            if self.uv.x > 0.5 {
                v = v.yx
                v.x += sqrt(self.uv.x) + sqrt(self.uv.y)
            } else {
                v = vec2f(0.25, 0.75)
            }
            self.fb0 = vec4f(v, self.uv)
        }
    }"#;
    for store in ["v = v.yx", "v.yx = v.xy", "v.xy = v.yx"] {
        let (bin, _) = compile_splash_mali(&source.replace("v = v.yx", store)).unwrap();
        let code = decode_stream(bin.fragment.first_tag, &bin.fragment.code_bytes).unwrap();
        for (x, expected) in [(1.0, [1.75, 1.0, 1.0, 0.25]), (0.25, [0.25, 0.75, 0.25, 0.25])] {
            let got = emulate(&code, bin.fragment.work_reg_count, &[], &[], &[[0.0; 4], [x, 0.25, 0.0, 0.0]]);
            assert_eq!(got.map(f32::from_bits), expected, "{store}");
        }
    }
}

#[test]
fn varying_exit_skips_both_distance_lookups() {
    let (bin, _) = compile_splash_mali(r#"{
        geom: shader.vertex_buffer(vec4f, nil)
        vertex_pos: shader.vertex_position(vec4f)
        fb0: shader.fragment_output(0, vec4f)
        data: shader.varying(vec4f)
        vertex: fn() {
            self.data = self.geom
            self.vertex_pos = vec4f(self.geom.xy, 0.0, 1.0)
        }
        shade: fn() -> vec4 {
            if self.data.x < 0.0 { return self.data }
            let d = vec2(sqrt(self.data.x), sqrt(self.data.y))
            return vec4(d, d.x * d.y, 1.0)
        }
        fragment: fn() {
            self.fb0 = self.shade()
        }
    }"#).unwrap();
    let code = decode_stream(bin.fragment.first_tag, &bin.fragment.code_bytes).unwrap();
    let jump = code.iter().position(|(_, _, b)| matches!(b, Bundle::Alu(a)
        if a.branch.is_some_and(|br| br.op == BranchOp::Jump && br.cond == BranchCond::IfFalse))).unwrap();
    let lookup = code.iter().position(|(_, _, b)| matches!(b, Bundle::Alu(a) if a.vlut.is_some())).unwrap();
    assert!(jump < lookup);
    let data = [-0.5, 0.25, 0.125, 0.75];
    for (input, expected) in [(data, data), ([0.25, 1.0, 0.0, 0.0], [0.5, 1.0, 0.5, 1.0])] {
        let got = emulate(&code, bin.fragment.work_reg_count, &[], &[], &[[0.0; 4], input]);
        assert_eq!(got.map(f32::from_bits), expected);
    }
}

#[test]
fn dynamic_smoothsteps_stay_behind_the_interior_exit() {
    let (bin, _) = compile_splash_mali(r#"{
        geom: shader.vertex_buffer(vec2f, nil)
        vertex_pos: shader.vertex_position(vec4f)
        fb0: shader.fragment_output(0, vec4f)
        uv: shader.varying(vec2f)
        vertex: fn() {
            self.uv = self.geom
            self.vertex_pos = vec4f(self.geom, 0.0, 1.0)
        }
        coverage: fn(d: float, h: float) -> float {
            if d < -1.0 - h { return 1.0 }
            return smoothstep(-1.0 - h, -1.0 + h, d) - smoothstep(-h, h, d)
        }
        fragment: fn() {
            let a = self.coverage(self.uv.x, self.uv.y)
            self.fb0 = vec4f(a, a, a, a)
        }
    }"#).unwrap();
    let code = decode_stream(bin.fragment.first_tag, &bin.fragment.code_bytes).unwrap();
    let jump = code.iter().position(|(_, _, b)| matches!(b, Bundle::Alu(a)
        if a.branch.is_some_and(|br| br.op == BranchOp::Jump && br.cond == BranchCond::IfFalse))).unwrap();
    let recip = code.iter().position(|(_, _, b)| matches!(b, Bundle::Alu(a)
        if a.vlut.is_some_and(|u| u.op == AluOp::Frcp))).unwrap();
    assert!(jump < recip);
    for (d, expected) in [(-2.0, 1.0), (-1.0, 0.5), (-0.5, 1.0), (0.0, 0.5), (1.0, 0.0)] {
        let varyings = [[0.0; 4], [d, 0.25, 0.0, 0.0]];
        let got = emulate(&code, bin.fragment.work_reg_count, &[], &[], &varyings);
        assert_eq!(got.map(f32::from_bits), [expected; 4]);
    }
}

#[test]
fn in_place_arithmetic_keeps_the_value_it_updates() {
    let mut p = MirProg::default();
    let input = p.vreg();
    let x = p.vreg();
    p.push(MirOp::LoadVaryVec4 {
        dsts: [Some(input), None, None, None], vary_index: 1,
        interp: VaryInterp::Flat, prec: MirPrecision::F32,
    });
    for (op, a, value) in [(AluOp::Fmul, input, 2.0f32), (AluOp::Fadd, x, 0.125)] {
        p.push(MirOp::BinaryImm {
            op, dst: x, a, mod_a: SrcMod::NONE, imm_bits: value.to_bits(), outmod: OutMod::None,
        });
    }
    p.push(MirOp::FragWriteOut { rgba: [Some(x); 4] });
    let stage = pack_program(&p).unwrap();
    let code = decode_stream(stage.first_tag, &stage.code_bytes).unwrap();
    for x in [-0.5, 0.25, 0.75] {
        let got = emulate(&code, stage.work_reg_count, &[], &[], &[[0.0; 4], [x; 4]]);
        assert_eq!(got.map(f32::from_bits), [x * 2.0 + 0.125; 4]);
    }
}

#[test]
fn clamping_one_consumer_keeps_the_shared_positive_value() {
    let mut p = MirProg::default();
    let input = p.vreg();
    p.push(MirOp::LoadVaryVec4 {
        dsts: [Some(input), None, None, None], vary_index: 1,
        interp: VaryInterp::Flat, prec: MirPrecision::F32,
    });
    let mut imm = |op, a, value: f32| {
        let dst = p.vreg();
        p.push(MirOp::BinaryImm {
            op, dst, a, mod_a: SrcMod::NONE, imm_bits: value.to_bits(), outmod: OutMod::None,
        });
        dst
    };
    let sum = imm(AluOp::Fadd, input, 0.25);
    let positive = imm(AluOp::Fmax, sum, 0.0);
    let clamped = imm(AluOp::Fmin, positive, 1.0);
    p.push(MirOp::FragWriteOut { rgba: [clamped, positive, clamped, positive].map(Some) });
    let stage = pack_program(&p).unwrap();
    let code = decode_stream(stage.first_tag, &stage.code_bytes).unwrap();
    for x in [-1.0f32, 0.25, 1.75] {
        let got = emulate(&code, stage.work_reg_count, &[], &[], &[[0.0; 4], [x; 4]]);
        let y = (x + 0.25).max(0.0);
        assert_eq!(got.map(f32::from_bits), [y.min(1.0), y, y.min(1.0), y]);
    }
}

#[test]
fn sink_pure_defs_reduces_96_live_colors_to_under_20() {
    use makepad_os_mali_midgard::pack::{peak_live_lanes, sethi_ullman_order, sink_pure_defs, VReg};
    fn binary(p: &mut MirProg, op: AluOp, a: VReg, b: VReg) -> VReg {
        let dst = p.vreg();
        p.push(MirOp::Binary { op, dst, a, b, mod_a: SrcMod::NONE, mod_b: SrcMod::NONE, outmod: OutMod::None });
        dst
    }
    fn imm(p: &mut MirProg, op: AluOp, a: VReg, value: f32) -> VReg {
        let dst = p.vreg();
        p.push(MirOp::BinaryImm { op, dst, a, mod_a: SrcMod::NONE, imm_bits: value.to_bits(), outmod: OutMod::None });
        dst
    }
    fn load(p: &mut MirProg, row: u16) -> [VReg;4] {
        let lanes = core::array::from_fn(|_| p.vreg());
        p.push(MirOp::LoadUboVec4 { dsts: lanes.map(Some), ubo_idx: 0, byte_offset: row*16 });
        lanes
    }
    let mut p = MirProg { ubo_count: 1, ..Default::default() };
    let mut colors = Vec::new();
    for row in 0..24 {
        let a = load(&mut p, 2*row);
        let b = load(&mut p, 2*row+1);
        let mix: [VReg;4] = core::array::from_fn(|i| {
            let delta = p.vreg();
            p.push(MirOp::Binary { op: AluOp::Fadd, dst: delta, a: b[i], b: a[i],
                mod_a: SrcMod::NONE, mod_b: SrcMod::NEG, outmod: OutMod::None });
            let scaled = imm(&mut p, AluOp::Fmul, delta, 0.375);
            binary(&mut p, AluOp::Fadd, a[i], scaled)
        });
        colors.push(mix);
    }
    let body_inputs: Vec<_> = (48..52).flat_map(|row| load(&mut p, row)).collect();
    let mut acc = body_inputs[0];
    for i in 0..500 { acc = binary(&mut p, AluOp::Fadd, acc, body_inputs[i%16]); }
    let mut out = [acc; 4];
    for color in colors { for i in 0..4 { out[i] = binary(&mut p, AluOp::Fadd, out[i], color[i]); } }
    p.push(MirOp::FragWriteOut { rgba: out.map(Some) });
    let before = peak_live_lanes(&p);
    assert!(sink_pure_defs(&mut p) > 0);
    sethi_ullman_order(&mut p);
    let after = peak_live_lanes(&p);
    assert!(before >= 110 && after <= 24, "peak {before} -> {after}");
    let stage = pack_program(&p).unwrap();
    assert!(stage.work_reg_count <= 14 && stage.peak_live_lanes <= 56);
    let code = decode_stream(stage.first_tag, &stage.code_bytes).unwrap();
    let values: Vec<f32> = (0..52*4).map(|w| ((w * 17 + 3) % 97) as f32 * 0.03125).collect();
    let bank: Vec<u8> = values.iter().flat_map(|v| v.to_le_bytes()).collect();
    let mut body = values[48*4];
    for i in 0..500 { body += values[48*4 + i%16]; }
    let mut expected = [body;4];
    for row in 0..24 {
        for i in 0..4 {
            let a = values[8*row+i];
            expected[i] += a + (values[8*row+4+i]-a)*0.375;
        }
    }
    assert_eq!(emulate(&code, stage.work_reg_count, &bank, &[], &[]), expected.map(f32::to_bits));
    eprintln!("Slider MIR: peak {before} -> {after}, packed peak={} work_regs={} bundles={}",
        stage.peak_live_lanes, stage.work_reg_count, stage.bundle_count);
}

/// The compiler's standalone workspace can evaluate Splash without constructing a
/// widget or opening a window. Supply the draw inputs and compile the widget's
/// actual pixel and material methods, including the stock Sdf2d implementation.
#[test]
fn compiles_stock_slider_flat_pixel_with_material() {
    fn script_body(module: &str) -> &str {
        module.split_once("script_mod! {").unwrap().1.trim_end().strip_suffix('}').unwrap()
    }
    let sdf = script_body(include_str!("../../../../../draw/src/shader/sdf.rs"));
    let material = script_body(include_str!("../../../../../draw/src/shader/surface.rs"));
    let slider = include_str!("../../../../../widgets/core/src/slider.rs");
    let flat = slider.split_once("mod.widgets.SliderFlat =").unwrap().1;
    let methods = flat.split_once("material_grad: fn").unwrap().1.split_once("\n        }\n    }").unwrap().0;
    let quad = DRAW_QUAD.split_once("    fragment: fn()").unwrap().0;
    let mut shader = format!("{sdf}\n{material}\nuse mod.sdf.*\nuse mod.shader.depth_clip\n{quad}\n");
    for family in ["color","color_2","border_color","border_color_2","handle_color","handle_color_2","val_color"] {
        for state in ["","_hover","_focus","_drag","_disabled"] {
            shader += &format!("{family}{state}: shader.uniform(vec4f)\n");
        }
    }
    for field in ["material_light","material_relief","material_finish","material_tune","material_shadow",
            "material_inner","material_light_ink","material_shadow_ink"] {
        shader += &format!("{field}: shader.uniform(vec4f)\n");
    }
    for field in ["border_size","border_radius","gradient_border_horizontal","gradient_fill_horizontal","color_dither",
            "val_padding","handle_size","material"] { shader += &format!("{field}: shader.uniform(f32)\n"); }
    for field in ["depth_clip","hover","focus","drag","disabled","slide_pos","origin_pos","arc_origin"] {
        shader += &format!("{field}: shader.instance(f32)\n");
    }
    shader += &format!("material_grad: fn{methods}\nfragment: fn() {{self.fb0 = depth_clip(self.world, self.pixel(), self.depth_clip)}}\n}}");
    with_splash_ir(&shader, |output,vm| {
        let mut ir = output.ir.clone();
        let info = makepad_shader::shader_ir_draw::build_sass_entries(output, &mut ir, vm)?;
        let draw = makepad_os_mali_midgard::compile_draw(&ir, &info)?;
        let f = draw.fragment;
        eprintln!("Stock SliderFlat FS: bundles={} work_regs={} peak={} bytes={}",
            f.bundle_count, f.work_reg_count, f.peak_live_lanes, f.code_bytes.len());
        assert!(f.peak_live_lanes < 64);
        Ok(())
    }).unwrap();
}

#[test]
fn compiles_stock_rotary_pixel_without_spilling() {
    let sdf = include_str!("../../../../../draw/src/shader/sdf.rs")
        .split_once("script_mod! {").unwrap().1.trim_end().strip_suffix('}').unwrap();
    let slider = include_str!("../../../../../widgets/core/src/slider.rs");
    let rotary = slider.split_once("mod.widgets.RotaryFlat =").unwrap().1;
    let pixel = rotary.split_once("pixel: fn()").unwrap().1.split_once("\n        }\n    }").unwrap().0;
    let quad = DRAW_QUAD.split_once("    fragment: fn()").unwrap().0;
    let mut shader = format!("{sdf}\nuse mod.sdf.*\nuse mod.shader.depth_clip\n\
        let theme = {{beveling: 1.0, color_d_hidden: #0000, color_u_hidden: #fff0}}\n{quad}\n");
    for family in ["color","color_2","border_color","border_color_2","handle_color","val_color","val_color_2"] {
        for state in ["","_hover","_focus","_drag","_disabled"] {
            shader += &format!("{family}{state}: shader.uniform(vec4f)\n");
        }
    }
    for field in ["border_size","gap","val_size","color_dither","val_padding"] {
        shader += &format!("{field}: shader.uniform(f32)\n");
    }
    for field in ["depth_clip","hover","focus","drag","disabled","slide_pos","origin_pos","arc_origin"] {
        shader += &format!("{field}: shader.instance(f32)\n");
    }
    shader += &format!("pixel: fn(){pixel}\nfragment: fn() {{self.fb0 = depth_clip(self.world, self.pixel(), self.depth_clip)}}\n}}");
    with_splash_ir(&shader, |output,vm| {
        let mut ir = output.ir.clone();
        let info = makepad_shader::shader_ir_draw::build_sass_entries(output, &mut ir, vm)?;
        let draw = makepad_os_mali_midgard::compile_draw(&ir, &info)?;
        let f = draw.fragment;
        eprintln!("RotaryFlat FS: bundles={} work_regs={} peak={} bytes={}",
            f.bundle_count, f.work_reg_count, f.peak_live_lanes, f.code_bytes.len());
        assert!(f.peak_live_lanes <= 64 && f.work_reg_count <= 16);
        Ok(())
    }).unwrap();
}

/// `DrawText` with the text override of `module`, as `platform_text_override` registers it.
fn compile_draw_text(module: &str) -> MaliDrawBinary {
    // Exercise the same Splash spread as the platform registration. The standalone
    // VM supplies the instance declarations normally installed by ScriptShader.
    let text = include_str!("../../../../../draw/src/shader/draw_text.rs");
    let atlas = text.split_once(&format!("mod {module} {{")).unwrap().1;
    let override_obj = atlas.split_once("mod.draw._DrawTextOverride = ").unwrap().1.split_once("\n        }\n    }").unwrap().0;
    let draw = text.split_once("do #(DrawText::script_shader(vm)){").unwrap().1
        .split_once("\n    }\n}").unwrap().0
        .replace("#(f32::EPSILON * 4.0)", &format!("{:?}", f32::EPSILON * 4.0))
        .replace("color: #fff", "color: instance(vec4f)")
        .replace("sdf_sharpness: 1.0", "sdf_sharpness: instance(f32)")
        .replace("sdf_luma_bias: 0.03", "sdf_luma_bias: instance(f32)");
    let types = DRAW_QUAD.split_once("\n{\n").unwrap().0;
    let coverage = include_str!("../../../../../platform/script/resources/glyph_coverage.splash");
    let shader = format!(r#"
        mod.glyph_coverage = {{}}
        {coverage}
        {types}
        mod.draw = {{DrawCallUniforms: DrawCallUniforms DrawPassUniforms: DrawPassUniforms DrawListUniforms: DrawListUniforms}}
        use mod.draw
        let geom = {{QuadVertex: QuadVertex QuadGeom: nil}}
        mod.draw._DrawTextOverride = {override_obj}
        {{
            rect_pos: instance(vec2f) rect_size: instance(vec2f) draw_clip: instance(vec4f)
            depth_clip: instance(f32) glyph_depth: instance(f32) texture_index: instance(f32)
            char_index: instance(f32) atlas_min: instance(vec2f) atlas_max: instance(vec2f)
            baseline_y: instance(f32) atlas_plane: instance(f32) aa_2x2: instance(f32)
            aa_4x4: instance(f32) stem_darken: instance(f32) stem_darken_max: instance(f32),
            {draw}
        }}
    "#);
    compile_splash_mali(&shader).unwrap().0
}

#[test]
fn atlas_draw_text_omits_slug_sampling() {
    let bin = compile_draw_text("sdf_only");
    let code = decode_stream(bin.fragment.first_tag, &bin.fragment.code_bytes).unwrap();
    let slots: Vec<_> = bin.textures.iter().filter(|t| matches!(t.name.to_string().as_str(),
        "curve_texture" | "band_texture")).map(|t| t.slot).collect();
    for (_,_,b) in &code {
        if let Bundle::Tex(t) = b {
            assert!(!slots.contains(&u32::from(t.texture_idx)), "slug texture sampled");
        }
        if let Bundle::Alu(a) = b {
            assert!(!a.branch.is_some_and(|br| br.op == BranchOp::Jump && br.offset < 0), "slug scan loop");
        }
    }
    // Up to eight registers a stage runs as many threads as with five.
    assert!(code.len() <= 128 && bin.fragment.work_reg_count <= 8, "FS {} bundles, {} regs", code.len(), bin.fragment.work_reg_count);
    assert!(bin.vertex.work_reg_count <= 8, "VS {} regs", bin.vertex.work_reg_count);
}

const GLYPH_MIN: [f32; 2] = [190.0, 90.0];
const GLYPH_SIZE: [f32; 2] = [40.0, 36.0];

/// The atlas-only text shader draws every kind of atlas glyph as the general one does.
#[test]
fn atlas_draw_text_matches_the_general_shader() {
    let shaders = ["slug_enabled", "sdf_only"].map(|module| {
        let bin = compile_draw_text(module);
        let vs = decode_stream(bin.vertex.first_tag, &bin.vertex.code_bytes).unwrap();
        let fs = decode_stream(bin.fragment.first_tag, &bin.fragment.code_bytes).unwrap();
        (bin, vs, fs)
    });
    const ATLAS: [f32; 2] = [512.0, 256.0];
    // Glyph kind and atlas plane.
    let glyphs = [(-1.0, 0.0), (-2.0, 1.0), (-5.0, 3.0), (0.0, 0.0), (0.0, 1.0), (0.0, 2.0), (0.0, 3.0), (1.0, 0.0), (2.0, 0.0)];
    // Signed pixels per texel and a rotation (cos, sin). A reflected
    // or rotated glyph must also move its antialiasing taps accordingly.
    let steps = [
        ([0.7f32, 0.9], [1.0, 0.0]),
        ([1.2, -1.1], [1.0, 0.0]),
        ([1.6, 1.4], [1.0, 0.0]),
        ([-3.0, 2.0], [1.0, 0.0]),
        ([0.5, 0.75], [0.6, 0.8]),
        ([1.0, 1.0], [0.0, 1.0]),
        ([0.2, 0.25], [1.0, 0.0]),
    ];
    let samples = [
        [0.0f32, 0.0], [0.37, 0.61], [0.52, 0.18], [0.83, 0.44], [1.0, 1.0],
        [0.25, 0.25], [0.5, 0.5], [0.75, 0.75],
    ];
    let colors = [[1.0f32, 1.0, 1.0, 1.0], [0.05, 0.1, 0.2, 1.0], [0.9, 0.3, 0.1, 0.6]];
    for (kind, plane) in glyphs {
        let mut partial = 0;
        for (step, color, at) in steps.iter().flat_map(|step| colors.iter().flat_map(move |color|
            samples.map(|at| (*step, *color, at))))
        {
            let ([sx, sy], [cos, sin]) = step;
            // Invert the glyph's screen-space transform. Each derivative
            // instruction reads one scalar component of the interpolated UV.
            let uv = [0, 1].map(|i| (GLYPH_MIN[i] + GLYPH_SIZE[i] * at[i]) / ATLAS[i]);
            let dx = [cos / (sx * ATLAS[0]), -sin / (sy * ATLAS[1])];
            let dy = [sin / (sx * ATLAS[0]), cos / (sy * ATLAS[1])];
            let texel = |t: &TexBundle, p: [f32; 4]| match t.op {
                TexOp::Dfdx | TexOp::Dfdy => {
                    let [u, v] = uv.map(|coord| (p[0] - coord).abs() < 0.00001);
                    assert_ne!(u, v, "derivative at {} for UV {uv:?}", p[0]);
                    let slope = if t.op == TexOp::Dfdx { dx } else { dy };
                    [slope[usize::from(v)]; 4]
                }
                _ if kind == -1.0 => [0.0; 4],
                _ => core::array::from_fn(|c| {
                    let c = c as f32;
                    0.5 + 0.5 * (p[0] * ATLAS[0] * (0.31 + 0.07 * c) + p[1] * ATLAS[1] * (0.43 - 0.05 * c) + c).sin()
                }),
            };
            let [general, atlas] = shaders.each_ref().map(|(bin, vs, fs)| {
                let (bank, attrs) = text_vertex(bin, ATLAS, at, kind, plane, color, step);
                let (position, varyings) = emulate_full(vs, bin.vertex.work_reg_count, &bank, &attrs, &[], &[false; 32]);
                let [x, y] = [0, 1].map(|i| (100.0 + at[i] * GLYPH_SIZE[i] * step.0[i].abs()) * step.0[i].signum());
                let expected = [384.0 + cos * x - sin * y, 256.0 + sin * x + cos * y];
                for i in 0..2 {
                    assert!((f32::from_bits(position[i]) - expected[i]).abs() < 0.001);
                }
                emulate_textured(fs, bin.fragment.work_reg_count, &bank, &[], &varyings, &[], &texel).0.map(f32::from_bits)
            });
            assert!(general.iter().zip(atlas).all(|(a, b)| (a - b).abs() < 0.001),
                "kind {kind} plane {plane} step {step:?} color {color:?} at {at:?}: {general:?} {atlas:?}");
            partial += usize::from(general[3] > 0.02 && general[3] < 0.98 * color[3]);
        }
        assert!(kind == -1.0 || partial >= 10, "kind {kind} plane {plane}: only {partial} pixels are partly covered");
    }
}

/// The uniform bank and attributes of one corner of a glyph.
fn text_vertex(bin: &MaliDrawBinary, atlas: [f32; 2], at: [f32; 2], kind: f32, plane: f32, color: [f32; 4],
               step: ([f32; 2], [f32; 2])) -> (Vec<u8>, Vec<[f32; 4]>) {
    let bytes = |f: &[f32]| f.iter().flat_map(|f| f.to_le_bytes()).collect::<Vec<u8>>();
    let (pass, mut list) = ortho_uniforms();
    let ([sx, sy], [cos, sin]) = step;
    list[0] = sx.signum() * cos;
    list[1] = sx.signum() * sin;
    list[4] = -sy.signum() * sin;
    list[5] = sy.signum() * cos;
    list[12] = 384.0;
    list[13] = 256.0;
    let (pass, list, call, dynamic) = (bytes(&pass), bytes(&list), bytes(&[0.0; 4]), bytes(&[0.0; 16]));
    let mut blocks: [&[u8]; block::COUNT] = [&[]; block::COUNT];
    for (at, data) in [(block::PASS, &pass), (block::DRAW_CALL, &call), (block::DRAW_LIST, &list), (block::DYN, &dynamic)] {
        blocks[usize::from(at)] = data;
    }
    let mut bank = bin.pack_bank(&bin.bank_copies(), &blocks, &[atlas; 5]).unwrap();
    bank[..32].copy_from_slice(&bytes(&[512.0, -300.0, 0.5, 0.0, 512.0, 300.0, 0.5, 0.0]));
    for (name, v) in [("radius", &[2.0f32][..]), ("cutoff", &[0.25]), ("aa_pad_px", &[1.0]), ("slug_viewport_px", &[1024.0, 600.0])] {
        if let Some(u) = bin.uniforms.iter().find(|u| u.name == LiveId::from_str(name)) {
            bank[u.offset as usize..][..v.len() * 4].copy_from_slice(&bytes(v));
        }
    }
    bank.resize(bank.len().next_multiple_of(16), 0);
    let fill = |fields: &[MaliField], words: u16, values: &[(&str, &[f32])]| {
        let mut record = vec![0.0f32; usize::from(words)];
        for (name, v) in values {
            if let Some(f) = fields.iter().find(|f| f.name == LiveId::from_str(name)) {
                record[f.offset as usize..][..v.len()].copy_from_slice(v);
            }
        }
        record.chunks(4).map(|c| core::array::from_fn(|i| c.get(i).copied().unwrap_or(0.0))).collect::<Vec<[f32; 4]>>()
    };
    let mut attrs = fill(&bin.geometry, bin.geometry_words, &[]);
    attrs[0][..2].copy_from_slice(&at);
    attrs.extend(fill(&bin.instance, bin.instance_words, &[
        ("rect_pos", &[100.0, 100.0]), ("rect_size", &[GLYPH_SIZE[0] * sx.abs(), GLYPH_SIZE[1] * sy.abs()]), ("draw_clip", &[0.0, 0.0, 1024.0, 600.0]),
        ("depth_clip", &[0.0]), ("texture_index", &[kind]), ("atlas_plane", &[plane]), ("baseline_y", &[17.0]),
        ("atlas_min", &GLYPH_MIN), ("atlas_max", &[0, 1].map(|i| GLYPH_MIN[i] + GLYPH_SIZE[i])), ("color", &color),
        ("sdf_sharpness", &[1.1]), ("sdf_luma_bias", &[0.03]),
    ]));
    (bank, attrs)
}

/// The pass and draw-list uniforms of an unscrolled 1024x600 screen.
fn ortho_uniforms() -> ([f32; 36], [f32; 24]) {
    let mut pass = [0.0f32; 36];
    for (i, v) in [(0, 2.0 / 1024.0), (5, -2.0 / 600.0), (10, 0.001), (12, -1.0), (13, 1.0), (15, 1.0), (16, 1.0), (21, 1.0), (26, 1.0), (31, 1.0), (32, 1.0)] {
        pass[i] = v;
    }
    let mut list = [0.0f32; 24];
    for i in [0, 5, 10, 15] { list[i] = 1.0; }
    (list[18], list[19]) = (1024.0, 600.0);
    (pass, list)
}

/// Draws one vertex of a vector fill or stroke and the pixel under it, as `(position, rgba)`.
fn emulate_vector_sample(bin: &MaliDrawBinary, uv: [f32; 2], stroke_mult: f32, color: u32, deriv: [f32; 2]) -> ([f32; 4], [f32; 4]) {
    let vs = decode_stream(bin.vertex.first_tag, &bin.vertex.code_bytes).unwrap();
    let fs = decode_stream(bin.fragment.first_tag, &bin.fragment.code_bytes).unwrap();
    assert!(!vs.iter().any(|(_, _, b)| matches!(b, Bundle::Alu(a) if [a.vmul, a.vadd, a.vlut].into_iter().flatten()
        .any(|alu| matches!(alu.op, AluOp::Ushr | AluOp::Ishl | AluOp::U2f)))), "vertex fetch unpacks, not the shader");
    let bytes = |f: &[f32]| f.iter().flat_map(|f| f.to_le_bytes()).collect::<Vec<u8>>();
    let (pass, list) = ortho_uniforms();
    let (pass, list, call, dynamic) = (bytes(&pass), bytes(&list), bytes(&[0.0; 4]), bytes(&[1.0, 1.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0]));
    let mut blocks: [&[u8]; block::COUNT] = [&[]; block::COUNT];
    for (at, data) in [(block::PASS, &pass), (block::DRAW_CALL, &call), (block::DRAW_LIST, &list), (block::DYN, &dynamic)] {
        blocks[usize::from(at)] = data;
    }
    let mut bank = bin.pack_bank(&bin.bank_copies(), &blocks, &[[1.0; 2]; 3]).unwrap();
    bank[..32].copy_from_slice(&bytes(&[512.0, -300.0, 0.5, 0.0, 512.0, 300.0, 0.5, 0.0]));
    bank.resize(bank.len().next_multiple_of(16), 0);

    let mut inst = vec![0.0f32; bin.instance_words as usize];
    let mut set = |name: &str, v: &[f32]| {
        if let Some(f) = bin.instance.iter().find(|f| f.name == LiveId::from_str(name)) {
            inst[f.offset as usize..][..v.len()].copy_from_slice(v);
        }
    };
    set("rect_pos", &[100.0, 100.0]);
    set("rect_size", &[64.0, 64.0]);
    set("draw_clip", &[0.0, 0.0, 1024.0, 600.0]);
    set("depth_clip", &[1.0]);
    set("color", &[-1.0; 4]);
    set("opacity", &[1.0]);
    let half = |a: f32, b: f32| u32::from(f32_to_f16(a)) | (u32::from(f32_to_f16(b)) << 16);
    // x y uv color, stroke_mult dist p0s p12, p3c param4 param5 zbias
    let geom = [10f32.to_bits(), 20f32.to_bits(), half(uv[0], uv[1]), color, stroke_mult.to_bits(), 0, 0, 0, half(0.0, 4.0), 0, (-1f32).to_bits(), 0];
    // Float hardware may flush denormals and quiet NaNs, so raw packed bits do not survive it.
    let as_float = |bits: u32| match f32::from_bits(bits) {
        f if f.is_subnormal() || f.is_nan() => 0.0,
        f => f,
    };
    let mut attrs: Vec<[f32; 4]> = geom.chunks(4).map(|c| core::array::from_fn(|i| as_float(c[i]))).collect();
    attrs.extend(inst.chunks(4).map(|c| core::array::from_fn(|i| c.get(i).copied().unwrap_or(0.0))));
    for a in &bin.packed_attributes {
        assert_eq!(a.stream, 0);
        let w = geom[usize::from(a.word)];
        attrs.push(match a.format {
            PackedFormat::Rg16F => [f16_to_f32(w as u16), f16_to_f32((w >> 16) as u16), 0.0, 1.0],
            PackedFormat::Rgba8Unorm => w.to_le_bytes().map(|b| f32::from(b) / 255.0),
        });
    }
    let (pos, varyings) = emulate_full(&vs, bin.vertex.work_reg_count, &bank, &attrs, &[], &[false; 32]);
    let texel = |t: &TexBundle, _input: [f32; 4]| match t.op {
        TexOp::Dfdx => [deriv[0]; 4],
        TexOp::Dfdy => [deriv[1]; 4],
        op => panic!("unexpected tex op {op:?}"),
    };
    let rgba = emulate_textured(&fs, bin.fragment.work_reg_count, &bank, &[], &varyings, &[], &texel).0;
    (pos.map(f32::from_bits), rgba.map(f32::from_bits))
}

fn emulate_vector_fill(bin: &MaliDrawBinary, color: u32) -> ([f32; 4], [f32; 4]) {
    emulate_vector_sample(bin, [0.75, 0.0], 1e6, color, [0.0, 0.0])
}

/// The app icons (`DrawSvg`) and every vector path (`DrawVector`), from their own sources.
#[test]
fn compiles_vector_and_svg_icon_shaders() {
    fn body<'a>(source: &'a str, head: &str) -> &'a str {
        source.split_once(head).unwrap().1.split_once("\n    }\n}").unwrap().0
    }
    let vector = body(include_str!("../../../../../draw/src/shader/draw_vector.rs"), "do #(DrawVector::script_shader(vm)){");
    let svg = body(include_str!("../../../../../draw/src/shader/draw_svg.rs"), "do #(DrawSvg::script_shader(vm)){")
        .replace("color: vec4(-1.0, -1.0, -1.0, -1.0)", "color: instance(vec4f)")
        .replace("opacity: 1.0", "opacity: instance(f32)");
    let types = DRAW_QUAD.split_once("\n{\n").unwrap().0;
    let coverage = include_str!("../../../../../platform/script/resources/glyph_coverage.splash");
    let prelude = format!(r#"
        mod.glyph_coverage = {{}}
        {coverage}
        {types}
        let VectorVertexPacked = struct{{
            x: f32, y: f32, uv: f32, color: f32, stroke_mult: f32, stroke_dist: f32,
            p0s: f32, p12: f32, p3c: f32, param4: f32, param5: f32, zbias: f32
        }}
        mod.draw = {{DrawCallUniforms: DrawCallUniforms DrawPassUniforms: DrawPassUniforms DrawListUniforms: DrawListUniforms}}
        use mod.draw
        let geom = {{VectorVertexPacked: VectorVertexPacked VectorGeomPacked: nil}}
        mod.draw.DrawVector = {{
            rect_pos: instance(vec2f) rect_size: instance(vec2f) draw_clip: instance(vec4f)
            depth_clip: instance(f32) draw_depth: instance(f32) pad1: instance(f32) pad2: instance(f32),
            {vector}
        }}
    "#);
    for (name, shader) in [
        ("DrawVector", format!("{prelude}\nmod.draw.DrawVector")),
        ("DrawSvg", format!("{prelude}\n{{{svg}\n}}")),
    ] {
        let (bin, _) = compile_splash_mali(&shader).unwrap_or_else(|e| panic!("{name}: {e}"));
        eprintln!("{name}: VS {} bytes, {} regs; FS {} bytes, {} regs; {} varyings, {} bytes",
            bin.vertex.code_bytes.len(), bin.vertex.work_reg_count, bin.fragment.code_bytes.len(),
            bin.fragment.work_reg_count, bin.varyings.len(), bin.varying_stride_bytes());
        assert_eq!(bin.textures.len(), 3, "{name}: gradients, feather curves and bands");
        assert_discards(name, &bin);
        assert_eq!(MaliDrawBinary::decode(&bin.encode().unwrap()).unwrap(), bin);
        let packed = |word, format| PackedAttribute { stream: 0, word, format };
        for word in [2, 6, 7, 8] {
            assert!(bin.packed_attributes.contains(&packed(word, PackedFormat::Rg16F)), "{name}: word {word}");
        }
        assert!(bin.packed_attributes.contains(&packed(3, PackedFormat::Rgba8Unorm)), "{name}");
        for color in [0xff8040c0u32, 0xffff_ffff, 0x8000_0040] {
            let (pos, rgba) = emulate_vector_fill(&bin, color);
            assert_eq!(pos, [110.0, 120.0, 0.5, 1.0], "{name}");
            let want = color.to_le_bytes().map(|b| f32::from(b) / 255.0);
            assert!(rgba.iter().zip(want).all(|(a, b)| (a - b).abs() < 1e-5), "{name}: {rgba:?} != {want:?}");
        }
        // When screen-space derivatives collapse to zero on triangle seams, fill fringes and
        // stroke edges must still fall back to smooth analytic coverage instead of 1-bit aliasing.
        for deriv in [[0.0, 0.0], [1.0, 0.0]] {
            let (_, fringe) = emulate_vector_sample(&bin, [0.25, 1.0], 1e6, 0xffff_ffff, deriv);
            assert!((fringe[3] - 0.5).abs() < 0.02, "{name} fill fringe deriv={deriv:?}: {fringe:?}");
        }
        for deriv in [[0.0, 0.0], [0.8, 0.0]] {
            let (_, stroke) = emulate_vector_sample(&bin, [0.2, 1.0], 1.25, 0xffff_ffff, deriv);
            assert!((stroke[3] - 0.5).abs() < 0.02, "{name} stroke edge deriv={deriv:?}: {stroke:?}");
        }
    }
}

#[test]
fn compiles_batched_draw_panel_surface_to_midgard_vliw() {
    let types = DRAW_QUAD.split_once("\n{\n").unwrap().0;
    let shader = format!(r#"
        {types}
        let IcoVertex = struct{{ pos: vec4f, normal: vec4f }}
        {{
            vertex_pos: shader.vertex_position(vec4f)
            fb0: shader.fragment_output(0, vec4f)
            draw_call: shader.uniform_buffer(DrawCallUniforms)
            draw_pass: shader.uniform_buffer(DrawPassUniforms)
            draw_list: shader.uniform_buffer(DrawListUniforms)
            facets: shader.vertex_buffer(IcoVertex, nil)
            records: shader.texture_2d(f32)
            mvp: shader.uniform(mat4x4f(
                1.0, 0.0, 0.0, 0.0,
                0.0, 1.0, 0.0, 0.0,
                0.0, 0.0, 1.0, 0.0,
                0.0, 0.0, 0.0, 1.0
            ))
            rect_pos: shader.instance(vec2f)
            rect_size: shader.instance(vec2f)
            draw_clip: shader.instance(vec4f)
            depth_clip: shader.instance(f32)
            draw_depth: shader.instance(f32)
            pad1: shader.instance(f32)
            pad2: shader.instance(f32)
            ink: shader.instance(vec4f)
            tail_ink: shader.instance(vec4f)
            clock: shader.instance(vec4f)
            pair: shader.instance(vec4f)
            format: shader.instance(vec3f)
            style: shader.instance(vec4f)
            facet: shader.varying(vec4f)
            tint: shader.varying(vec4f)
            age_depth: fn(now: f32, stamp: f32) -> f32 {{
                if stamp == self.clock.z {{ return 0.0 }}
                let age = max(0.0, now - stamp)
                return age / (1.25 + age)
            }}
            vertex: fn() {{
                let at = self.facets.pos
                let now = self.clock.x + self.clock.w * max(0.0, self.draw_pass.time - self.clock.y)
                let meta = self.records.sample_nearest(vec2(self.facets.normal.w, 0.5), 0.0)
                let front = self.age_depth(now, meta.x)
                let back = self.age_depth(now, meta.y)
                let z = mix(front, back, at.z)
                let scale = 1.0 / (1.0 + 2.65 * self.format.x * z)
                let point = self.rect_pos + self.rect_size * mix(vec2(0.62, 0.015), at.xy, scale)
                let clipped = clamp(clamp(point, self.draw_clip.xy, self.draw_clip.zw) + self.draw_list.view_shift,
                    self.draw_list.view_clip.xy, self.draw_list.view_clip.zw)
                self.vertex_pos = self.mvp * vec4(clipped.x, clipped.y, self.draw_depth + self.draw_call.zbias, 1.0)
                let n = self.facets.normal.xyz * vec3(back - front, back - front, 1.0)
                let light = abs(dot(n, vec3(-0.40, 0.82, 0.41))) / max(length(n), 0.00000001)
                self.facet = vec4(at.z, at.w, 0.53 + 0.34 * light, 0.045 + 0.07 * meta.z)
                let green = mix(self.ink.rgb, self.tail_ink.rgb, smoothstep(0.0, 0.48, z))
                let alpha = self.ink.a * 0.98
                self.tint = vec4(mix(green, vec3(0.09, 0.38, 0.39), smoothstep(0.29, 0.94, z)) * alpha, alpha)
            }}
            pixel: fn() {{
                if self.facet.y < 0.9999 {{ return vec4(0.0) }}
                let width = max(abs(dFdx(self.facet.x)) + abs(dFdy(self.facet.x)), 0.001)
                let ridge = 1.0 - smoothstep(0.0, min(width * 0.9, 0.32), self.facet.x)
                return vec4(self.tint.rgb * (self.facet.z + ridge * self.facet.w), self.tint.a)
            }}
            fragment: fn() {{
                self.fb0 = self.pixel()
            }}
        }}
    "#);
    let (bin, raw) = compile_splash_mali(&shader).unwrap();
    let v_dec = decode_stream(bin.vertex.first_tag, &bin.vertex.code_bytes).unwrap();
    let f_dec = decode_stream(bin.fragment.first_tag, &bin.fragment.code_bytes).unwrap();
    assert_eq!(bin.geometry_words, 8, "IcoVertex is vec4 pos + vec4 normal");
    assert_eq!(bin.textures.len(), 1, "strip metadata binds at texture slot 0");
    assert_eq!(bin.textures[0].slot, 0);
    let mvp_u = bin.uniforms.iter().find(|u| u.block == block::DYN && u.words == 16)
        .expect("pre-multiplied mvp must live in block::DYN as 16 words");
    let pass_u = bin.uniforms.iter().find(|u| u.block == block::PASS).unwrap();
    let list_u = bin.uniforms.iter().find(|u| u.block == block::DRAW_LIST).unwrap();
    let ubo_offsets: Vec<u32> = v_dec.iter().flat_map(|(_, _, b)| match b {
        Bundle::Ldst(l) => [l.op0, l.op1].into_iter()
            .filter(|w| w.op == LdstOp::LdUboInt4)
            .map(|w| u32::from(w.offset))
            .collect::<Vec<_>>(),
        _ => Vec::new(),
    }).collect();
    assert!(
        ubo_offsets.iter().any(|&o| o >= mvp_u.offset && o < mvp_u.offset + 64),
        "VS must load pre-multiplied mvp from UBO 0 ({}..{}), saw {:?}",
        mvp_u.offset, mvp_u.offset + 64, ubo_offsets
    );
    assert!(
        !ubo_offsets.iter().any(|&o| o >= pass_u.offset && o < pass_u.offset + 128),
        "VS must not load camera_projection/camera_view ({}..{}), saw {:?}",
        pass_u.offset, pass_u.offset + 128, ubo_offsets
    );
    assert!(
        !ubo_offsets.iter().any(|&o| o >= list_u.offset && o < list_u.offset + 64),
        "VS must not load view_transform ({}..{}), saw {:?}",
        list_u.offset, list_u.offset + 64, ubo_offsets
    );
    assert!(
        v_dec.iter().any(|(_, tag, b)| *tag == BundleTag::Texture4Vtx
            && matches!(b, Bundle::Tex(t) if t.vertex_stage && t.op == TexOp::Sample2dImplicit && t.texture_idx == 0)),
        "vertex shader must emit TAG_TEXTURE_4_VTX normal sample for strip metadata"
    );
    assert!(
        bin.vertex.work_reg_count <= 6,
        "draw_panel_surface VS work_reg_count={} exceeded <= r6 budget",
        bin.vertex.work_reg_count
    );
    assert!(bin.fragment.work_reg_count <= 6);
    assert!(f_dec.iter().any(|(_, _, b)| matches!(b, Bundle::Tex(t) if t.op == TexOp::Dfdx)));
    assert!(f_dec.iter().any(|(_, _, b)| matches!(b, Bundle::Tex(t) if t.op == TexOp::Dfdy)));
    eprintln!(
        "Batched draw_panel_surface MKPMAL1: {} B total | VS {} B, {} work regs, {} bundles | FS {} B, {} work regs, {} bundles | {} varyings ({} B/vert)",
        raw.len(),
        bin.vertex.code_bytes.len(),
        bin.vertex.work_reg_count,
        v_dec.len(),
        bin.fragment.code_bytes.len(),
        bin.fragment.work_reg_count,
        f_dec.len(),
        bin.varyings.len(),
        bin.varying_stride_bytes(),
    );
}

#[test]
fn f32_f16_ieee754_roundtrip_edge_cases() {
    // Signed zeros
    assert_eq!(f32_to_f16(0.0f32), 0x0000);
    assert_eq!(f32_to_f16(-0.0f32), 0x8000);
    assert_eq!(f16_to_f32(0x0000).to_bits(), 0.0f32.to_bits());
    assert_eq!(f16_to_f32(0x8000).to_bits(), (-0.0f32).to_bits());

    // Exact normals and boundaries
    assert_eq!(f32_to_f16(1.0), 0x3C00);
    assert_eq!(f32_to_f16(-1.0), 0xBC00);
    assert_eq!(f32_to_f16(0.5), 0x3800);
    assert_eq!(f32_to_f16(65504.0), 0x7BFF); // max finite f16
    assert_eq!(f16_to_f32(0x7BFF), 65504.0);
    assert_eq!(f32_to_f16(-65504.0), 0xFBFF);
    assert_eq!(f16_to_f32(0xFBFF), -65504.0);

    // Overflow to +-Inf (including RNE rounding 65520.0 -> +Inf, while 65519.0 -> 65504.0)
    assert_eq!(f32_to_f16(65519.0), 0x7BFF);
    assert_eq!(f32_to_f16(65520.0), 0x7C00);
    assert_eq!(f32_to_f16(65536.0), 0x7C00);
    assert_eq!(f32_to_f16(-65536.0), 0xFC00);
    assert!(f16_to_f32(0x7C00).is_infinite() && f16_to_f32(0x7C00).is_sign_positive());
    assert!(f16_to_f32(0xFC00).is_infinite() && f16_to_f32(0xFC00).is_sign_negative());

    // NaN preservation (always quieted with non-zero mantissa)
    let qnan = f32_to_f16(f32::NAN);
    assert_eq!(qnan & 0x7C00, 0x7C00);
    assert_ne!(qnan & 0x03FF, 0);
    assert!(f16_to_f32(qnan).is_nan());

    // Subnormals: smallest positive subnormal = 2^-24, largest subnormal = 1023 * 2^-24, min normal = 2^-14
    let min_sub = f32::from_bits(0x3380_0000); // 2^-24
    assert_eq!(f32_to_f16(min_sub), 0x0001);
    assert_eq!(f16_to_f32(0x0001), min_sub);
    assert_eq!(f32_to_f16(-min_sub), 0x8001);
    assert_eq!(f16_to_f32(0x8001), -min_sub);

    // Underflow with RNE ties-to-even: 0.5 * 2^-24 = 2^-25 rounds to even (0x0000);
    // 1.5 * 2^-24 rounds to even (0x0002); 2.5 * 2^-24 rounds to even (0x0002).
    assert_eq!(f32_to_f16(0.5 * min_sub), 0x0000);
    assert_eq!(f32_to_f16(1.5 * min_sub), 0x0002);
    assert_eq!(f32_to_f16(2.5 * min_sub), 0x0002);
    assert_eq!(f32_to_f16(3.5 * min_sub), 0x0004);

    // Normal RNE ties-to-even around 1.0 (ULP = 2^-10 = 1/1024; half-ULP = 1/2048):
    // 1.0 + 0.5*ULP -> even (1.0 = 0x3C00); 1.0 + 1.5*ULP -> even (0x3C02).
    let half_ulp = 1.0f32 / 2048.0;
    assert_eq!(f32_to_f16(1.0 + half_ulp), 0x3C00);
    assert_eq!(f32_to_f16(1.0 + 3.0 * half_ulp), 0x3C02);
    assert_eq!(f32_to_f16(1.0 + 5.0 * half_ulp), 0x3C02);
    assert_eq!(f32_to_f16(1.0 + 7.0 * half_ulp), 0x3C04);

    // Exhaustive roundtrip across all 65,536 binary16 encodings (excluding NaN payload differences).
    for h in 0u16..=u16::MAX {
        let f = f16_to_f32(h);
        if (h & 0x7C00) == 0x7C00 && (h & 0x03FF) != 0 {
            assert!(f.is_nan(), "h={h:#06x} should decode to NaN");
        } else {
            assert_eq!(f32_to_f16(f), h, "roundtrip failed for h={h:#06x} (f={f})");
        }
    }
}

#[test]
fn midgard_f16_alu_and_ldst_bitfields_roundtrip() {
    // 1. Bits16 vector ALU with rep_low / rep_high, abs / neg, OutMod::Clamp0_1.
    let alu16 = VectorAlu {
        unit: AluUnit::Vadd,
        op: AluOp::Fadd,
        reg_mode: RegMode::Bits16,
        dest_override: DestOverride::None,
        dst: 2,
        src1: 1,
        src2: 3,
        has_inline_const: false,
        mask: WriteMask(0xA5),
        swizzle1: Swizzle::lanes(3, 2, 1, 0),
        swizzle2: Swizzle::lanes(0, 1, 2, 3),
        mod1: SrcMod { abs: true, neg: false, half: false, rep_low: true, rep_high: false },
        mod2: SrcMod { abs: false, neg: true, half: false, rep_low: false, rep_high: true },
        outmod: OutMod::Clamp0_1,
    };
    let word16 = alu16.try_encode_alu_word().expect("valid Bits16 op");
    let dec16 = VectorAlu::decode(AluUnit::Vadd, alu16.encode_reg_info(), word16).expect("decode Bits16");
    assert_eq!(dec16, alu16);

    // 2. Bits32 mixed upper-half widening + DestOverride::Lower / Upper narrowing.
    for ov in [DestOverride::Lower, DestOverride::Upper] {
        let alu_mix = VectorAlu {
            unit: AluUnit::Vmul,
            op: AluOp::Fmul,
            reg_mode: RegMode::Bits32,
            dest_override: ov,
            dst: 4,
            src1: 1,
            src2: 2,
            has_inline_const: false,
            mask: WriteMask::Y,
            swizzle1: Swizzle::YYYY,
            swizzle2: Swizzle::ZZZZ,
            mod1: SrcMod::widen(false, true, true),
            mod2: SrcMod::NONE,
            outmod: OutMod::ClampPos,
        };
        let w = alu_mix.try_encode_alu_word().expect("valid widening/narrowing op");
        let d = VectorAlu::decode(AluUnit::Vmul, alu_mix.encode_reg_info(), w).unwrap();
        assert_eq!(d, alu_mix);
    }

    // 3. writeout_from_f16 (both lo and hi halves) roundtrips cleanly.
    for upper in [false, true] {
        let wo = AluBundle::writeout_from_f16(3, upper, Swizzle::BGRA);
        let bytes = wo.encode(BundleTag::EndOfShader);
        let (dec, next) = AluBundle::decode(wo.tag(), &bytes).unwrap();
        assert_eq!(next, BundleTag::EndOfShader);
        assert_eq!(dec, wo);
        let vm = dec.vmul.unwrap();
        assert!(vm.mod2.half && vm.mod2.widen_upper() == upper);
    }

    // 4. LdVary16 (0x99) and StVary16 (0xD5) roundtrip cleanly.
    let ld16_lo = LdstWord::ld_vary_16(1, 2, 0x3, VaryInterp::Perspective);
    let ld16_hi = LdstWord::ld_vary_16(1, 3, 0xC, VaryInterp::Flat);
    let st16 = LdstWord::st_vary_16(reg::LDST_DATA, 2, 0x3);
    assert_eq!(LdstWord::decode_u60(ld16_lo.encode_u60()), Some(ld16_lo));
    assert_eq!(LdstWord::decode_u60(ld16_hi.encode_u60()), Some(ld16_hi));
    assert_eq!(LdstWord::decode_u60(st16.encode_u60()), Some(st16));
    assert_eq!(ld16_lo.swizzle, Swizzle::lanes(0, 1, 0, 1));

    // 5. Forbidden encodings are rejected fail-closed.
    let mut bad_rep = alu16;
    bad_rep.mod1.rep_low = true;
    bad_rep.mod1.rep_high = true;
    assert!(bad_rep.try_encode_alu_word().is_none(), "rep_low && rep_high must be rejected");

    let mut bad_half_in_16 = alu16;
    bad_half_in_16.mod1.half = true;
    assert!(bad_half_in_16.try_encode_alu_word().is_none(), "half in Bits16 must be rejected");

    let bad_vlut16 = VectorAlu {
        unit: AluUnit::Vlut,
        op: AluOp::Frcp,
        reg_mode: RegMode::Bits16,
        dest_override: DestOverride::None,
        dst: 0,
        src1: 1,
        src2: 1,
        has_inline_const: false,
        mask: WriteMask(0x0F),
        swizzle1: Swizzle::XYZW,
        swizzle2: Swizzle::XYZW,
        mod1: SrcMod::NONE,
        mod2: SrcMod::NONE,
        outmod: OutMod::None,
    };
    assert!(bad_vlut16.try_encode_alu_word().is_none(), "VLUT Bits16 must be rejected");

    let mut bad_vlut_ov = bad_vlut16;
    bad_vlut_ov.reg_mode = RegMode::Bits32;
    bad_vlut_ov.dest_override = DestOverride::Lower;
    assert!(bad_vlut_ov.try_encode_alu_word().is_none(), "VLUT dest_override must be rejected");

    // Verify AluOp::supports_f16 matrix.
    for op in [AluOp::Fadd, AluOp::Fmul, AluOp::Fmin, AluOp::Fmax, AluOp::Fmov, AluOp::Iand, AluOp::Ior, AluOp::Inot, AluOp::Ixor, AluOp::Imov] {
        assert!(op.supports_f16(), "{op:?} should support f16");
    }
    for op in [AluOp::Frcp, AluOp::Frsqrt, AluOp::Fsqrt, AluOp::Fexp2, AluOp::Flog2, AluOp::Fsin, AluOp::Fcos, AluOp::Flt, AluOp::Iadd] {
        assert!(!op.supports_f16(), "{op:?} must NOT run in Bits16");
    }
}

/// The pixel a clip probe leaves when the vertex stage writes each varying at `store(offset)` in
/// its record and the fragment stage reads it at `fetch(offset)`; `None` when it is discarded.
fn emulate_clip_probe(p: &ClipProbe, store: fn(usize) -> usize, fetch: fn(usize) -> usize) -> Option<[u8; 4]> {
    let run = |stage: &F16ProbeStage, attrs: &[[f32; 4]], varyings: &[[f32; 4]]| {
        let code = decode_stream(stage.first_tag, &stage.code_bytes).unwrap();
        emulate_full(&code, stage.work_reg_count, &[], attrs, varyings, &[])
    };
    let (_, stored) = run(&p.spec.vertex, &[[0.0, 0.0, 0.0, 1.0], p.spec.center_attr1], &[]);
    let mut record = [0.0f32; 32];
    let mut loaded = vec![[0.0, 0.0, 0.0, 1.0]; p.spec.varying_meta.len() + 1];
    let lanes = |f| (1..=4).find(|&n| MaliFormat::f32_lanes(n) == f).unwrap() as usize;
    for v in &p.spec.varying_meta {
        let (at, n) = (store(v.byte_offset as usize) / 4, lanes(v.format));
        record[at..at + n].copy_from_slice(&stored[v.slot as usize][..n]);
    }
    for v in &p.spec.varying_meta {
        let (at, n) = (fetch(v.byte_offset as usize) / 4, lanes(v.format));
        loaded[v.slot as usize][..n].copy_from_slice(&record[at..at + n]);
    }
    let (rgba, _) = run(&p.spec.fragment, &[], &loaded);
    (rgba != DISCARDED).then(|| rgba_to_bgra8(rgba.map(f32::from_bits)))
}

/// On hardware that follows our model every clip probe shows its expected pixel, and each way of
/// misplacing a four-lane varying fails a probe that has no discard.
#[test]
fn clip_probes_pass_as_modelled_and_detect_misplaced_varyings() {
    let probes = all_clip_probes();
    let failing = |store, fetch| -> Vec<&str> {
        let fails = |p: &&ClipProbe| match emulate_clip_probe(p, store, fetch) {
            Some(px) => p.killed || !check_bgra8_within_1_lsb(px, p.spec.expected_bgra8),
            None => !p.killed,
        };
        probes.iter().filter(fails).map(|p| p.spec.name).collect()
    };
    let exact: fn(usize) -> usize = |o| o;
    let down8: fn(usize) -> usize = |o| o & !7;
    let up8: fn(usize) -> usize = |o| (o + 7) & !7;
    let down16: fn(usize) -> usize = |o| o & !15;
    assert_eq!(failing(exact, exact), [""; 0]);
    let odd = ["T_VARY_FLAT_4", "T_VARY_FLAT_12", "T_VARY_FLAT_20", "T_VARY_PERSPECTIVE_20", "T_VARY_NEIGHBOURS_20"];
    for wrong in [down8, up8] {
        for (store, fetch) in [(exact, wrong), (wrong, exact)] {
            let failed = failing(store, fetch);
            assert!(odd.iter().all(|name| failed.contains(name)), "{failed:?}");
            assert!(!failed.contains(&"T_VARY_FLAT_8"), "{failed:?}");
        }
    }
    // A store and a fetch rounded alike still agree, but overwrite the varying before.
    assert!(failing(down8, down8).contains(&"T_VARY_NEIGHBOURS_20"));
    assert!(failing(exact, down16).contains(&"T_VARY_FLAT_8"));
    // A clip rectangle fetched one lane low discards everything: the draw vanishes.
    let stroke = probes.iter().find(|p| p.spec.name == "T_STROKE").unwrap();
    assert_eq!(emulate_clip_probe(stroke, exact, down8), None);
}

#[test]
fn emulates_all_f16_silicon_probes_bit_exact() {
    for probe in all_f16_probes() {
        let vs_dec = decode_stream(probe.vertex.first_tag, &probe.vertex.code_bytes)
            .unwrap_or_else(|e| panic!("{} VS decode failed: {e}", probe.name));
        let fs_dec = decode_stream(probe.fragment.first_tag, &probe.fragment.code_bytes)
            .unwrap_or_else(|e| panic!("{} FS decode failed: {e}", probe.name));

        let mut varying_is_f16 = vec![false; 8];
        for vm in &probe.varying_meta {
            let is_16 = matches!(
                vm.format,
                MaliFormat::R16F | MaliFormat::Rg16F | MaliFormat::Rgb16F | MaliFormat::Rgba16F
            );
            varying_is_f16[vm.slot as usize] = is_16;
        }
        let attrs = [[0.0, 0.0, 0.0, 1.0], probe.center_attr1];
        let (_vs_pos, stored_varyings) =
            emulate_full(&vs_dec, probe.vertex.work_reg_count, &[], &attrs, &[], &varying_is_f16);
        let (rgba_bits, _) =
            emulate_full(&fs_dec, probe.fragment.work_reg_count, &[], &[], &stored_varyings, &varying_is_f16);
        let rgba = rgba_bits.map(f32::from_bits);
        for c in 0..4 {
            assert!(
                (rgba[c] - probe.expected_rgba[c]).abs() <= 1e-4,
                "probe {} channel {} mismatch: got {} expected {} (full={:?})",
                probe.name,
                c,
                rgba[c],
                probe.expected_rgba[c],
                rgba
            );
        }
        let bgra8 = rgba_to_bgra8(rgba);
        assert!(
            check_bgra8_within_1_lsb(bgra8, probe.expected_bgra8),
            "probe {} BGRA8 mismatch: got {:?} expected {:?}",
            probe.name,
            bgra8,
            probe.expected_bgra8
        );
    }
}

#[test]
fn mkpmal1_f16_varying_roundtrip_and_fail_closed_flags() {
    assert_eq!(COMPILER_ABI_VERSION, 24);
    let (mut bin, _) = compile_splash_mali(DRAW_QUAD).unwrap();
    // Inject mixed f32 + f16 varyings (including 3-lane f16 -> 6 bytes, padded to multiple of 4 stride!).
    bin.varyings = vec![
        MaliVarying { slot: 1, lanes: 4, interp: VaryInterp::Perspective, is_f16: false, byte_offset: 0 },
        MaliVarying { slot: 2, lanes: 4, interp: VaryInterp::Perspective, is_f16: true, byte_offset: 16 },
        MaliVarying { slot: 3, lanes: 2, interp: VaryInterp::Flat, is_f16: true, byte_offset: 24 },
        MaliVarying { slot: 4, lanes: 1, interp: VaryInterp::ScreenLinear, is_f16: true, byte_offset: 28 },
    ];
    assert_eq!(bin.varying_stride_bytes(), 32, "16 + 8 + 4 + 2 = 30 rounded up to multiple of 4 = 32");

    let encoded = bin.encode().expect("encode f16 varyings");
    let decoded = MaliDrawBinary::decode(&encoded).expect("decode f16 varyings");
    assert_eq!(decoded.varyings, bin.varyings);
    assert_eq!(decoded.varying_stride_bytes(), 32);

    // Header is 64 bytes (`MKPMAL_HEADER_LEN`, `b[12..16]` = CRC32 of `b[16..]`), followed by
    // geometry+instance fields (16 bytes each: u64 name + u16 offset + u16 words + 4 pad), then
    // varying records (8 bytes each).
    let vary_off = 64 + (bin.geometry.len() + bin.instance.len()) * 16;
    assert_eq!(encoded[vary_off + 3], VaryInterp::Perspective as u8);
    assert_eq!(encoded[vary_off + 8 + 3], (VaryInterp::Perspective as u8) | 0x80);
    assert_eq!(encoded[vary_off + 16 + 3], (VaryInterp::Flat as u8) | 0x80);

    // Helper to patch bytes and recompute header CRC-32 so we test decoder flag validation, not CRC!
    let with_crc = |mut buf: Vec<u8>| -> Vec<u8> {
        let crc = makepad_os_core::abi::crc32_ieee(&buf[16..]);
        buf[12..16].copy_from_slice(&crc.to_le_bytes());
        buf
    };

    // Reserved bit 4 set in flags byte (s[3] & !0x83 != 0) must fail closed.
    let mut bad_flag = encoded.clone();
    bad_flag[vary_off + 3] |= 0x10;
    assert!(MaliDrawBinary::decode(&with_crc(bad_flag)).is_err(), "reserved varying flag bit must fail closed");

    // Invalid interp value 3 (s[3] & 0x03 == 3) must fail closed.
    let mut bad_interp = encoded.clone();
    bad_interp[vary_off + 3] = 0x83;
    assert!(MaliDrawBinary::decode(&with_crc(bad_interp)).is_err(), "interp=3 must fail closed");

    // Out-of-range lanes (0 or 5) must fail closed.
    let mut bad_lanes = encoded.clone();
    bad_lanes[vary_off + 2] = 0;
    assert!(MaliDrawBinary::decode(&with_crc(bad_lanes)).is_err(), "lanes=0 must fail closed");
    let mut bad_lanes5 = encoded.clone();
    bad_lanes5[vary_off + 2] = 5;
    assert!(MaliDrawBinary::decode(&with_crc(bad_lanes5)).is_err(), "lanes=5 must fail closed");
}

#[test]
fn explicit_f16_splash_shader_emulates_bit_exact() {
    // Explicit f16 Splash shader: f32 position & UV stay 100% f32, while color varying `tint: vec4h`
    // and fragment color grading run in native `Bits16` + `LD_VARY_16`/`ST_VARY_16` + `writeout_from_f16`!
    let shader = r#"{
        geom: shader.vertex_buffer(vec2f, nil)
        vertex_pos: shader.vertex_position(vec4f)
        fb0: shader.fragment_output(0, vec4f)
        c0: shader.uniform(vec4f)
        c1: shader.uniform(vec4f)
        uv: shader.varying(vec2f)
        tint: shader.varying(vec4h)
        vertex: fn() {
            self.uv = self.geom
            let a = vec4h(f16(self.c0.x), f16(self.c0.y), f16(self.c0.z), f16(self.c0.w))
            let b = vec4h(f16(self.c1.x), f16(self.c1.y), f16(self.c1.z), f16(self.c1.w))
            self.tint = mix(a, b, f16(self.geom.x))
            self.vertex_pos = vec4f(self.geom.x * 2.0 - 1.0, 1.0 - self.geom.y * 2.0, 0.0, 1.0)
        }
        fragment: fn() {
            let gain = f16(clamp(self.uv.y * 0.5 + 0.5, 0.0, 1.0))
            let scaled = self.tint * vec4h(gain, gain, gain, 1.0h)
            let boosted = clamp(scaled + vec4h(0.0625h, 0.125h, 0.0h, 0.0h), vec4h(0.0h), vec4h(1.0h))
            self.fb0 = vec4f(f32(boosted.x), f32(boosted.y), f32(boosted.z), f32(boosted.w))
        }
    }"#;

    let (bin, _) = compile_splash_mali(shader).unwrap();
    // Verify varying layout: `uv: vec2f` (8 B) + `tint: vec4h` (8 B, halved from 16 B!) = 16 B stride!
    assert_eq!(bin.varyings.len(), 2);
    assert_eq!((bin.varyings[0].lanes, bin.varyings[0].is_f16), (2, false));
    assert_eq!((bin.varyings[1].lanes, bin.varyings[1].is_f16), (4, true));
    assert_eq!(bin.varying_stride_bytes(), 16, "f32 vec2 (8B) + f16 vec4 (8B) = 16B stride (halved from 24B)");
    assert!(bin.vertex.work_reg_count <= 4, "VS work_reg_count={} must fit <= 4 tier", bin.vertex.work_reg_count);
    assert!(bin.fragment.work_reg_count <= 4, "FS work_reg_count={} must fit <= 4 tier", bin.fragment.work_reg_count);

    let v_dec = decode_stream(bin.vertex.first_tag, &bin.vertex.code_bytes).unwrap();
    let f_dec = decode_stream(bin.fragment.first_tag, &bin.fragment.code_bytes).unwrap();

    // Verify native Bits16 ALU ops and StVary16 / LdVary16 were emitted.
    let has_bits16 = |dec: &[(usize, BundleTag, Bundle)]| {
        dec.iter().any(|(_, _, b)| match b {
            Bundle::Alu(a) => [a.vmul, a.vadd, a.vlut]
                .into_iter()
                .flatten()
                .any(|op| op.reg_mode == RegMode::Bits16),
            _ => false,
        })
    };
    assert!(has_bits16(&v_dec), "VS should emit Bits16 ops for explicit vec4h mix");
    assert!(has_bits16(&f_dec), "FS should emit Bits16 ops for explicit vec4h shading");
    assert!(
        v_dec.iter().any(|(_, _, b)| matches!(b, Bundle::Ldst(l) if l.op0.op == LdstOp::StVary16 || l.op1.op == LdstOp::StVary16)),
        "VS should emit ST_VARY_16 for explicit vec4h varying"
    );
    assert!(
        f_dec.iter().any(|(_, _, b)| matches!(b, Bundle::Ldst(l) if l.op0.op == LdstOp::LdVary16 || l.op1.op == LdstOp::LdVary16)),
        "FS should emit LD_VARY_16 for explicit vec4h varying"
    );
    assert!(
        matches!(f_dec.last(), Some((_, _, Bundle::Alu(a))) if a.is_writeout() && a.vmul.is_some_and(|m| m.mod2.half)),
        "FS should terminate with 1-bundle writeout_from_f16"
    );

    // Emulate full VS -> FS pipeline and check against f32 reference within <= 2e-3!
    let mut bank = vec![0u8; bin.cbuf0_bytes.max(32) as usize];
    // Viewport prefix: identity NDC passthrough
    let vp: [f32; 8] = [1.0, 1.0, 1.0, 0.0, 0.0, 0.0, 0.0, 0.0];
    for (i, w) in vp.iter().enumerate() {
        bank[i * 4..i * 4 + 4].copy_from_slice(&w.to_le_bytes());
    }
    let c0 = [0.2f32, 0.35, 0.5, 0.8];
    let c1 = [0.8f32, 0.65, 0.25, 1.0];
    for u in &bin.uniforms {
        let vals = match u.name.to_string().as_str() {
            "c0" => &c0,
            "c1" => &c1,
            other => panic!("unexpected uniform {other}"),
        };
        for (dst, f) in bank[u.offset as usize..].chunks_exact_mut(4).zip(vals) {
            dst.copy_from_slice(&f.to_le_bytes());
        }
    }

    let mut vary_is_16 = vec![false; 8];
    for v in &bin.varyings {
        vary_is_16[v.slot as usize] = v.is_f16;
    }

    for [gx, gy] in [[0.0f32, 0.0], [0.25, 0.5], [0.75, 0.9], [1.0, 1.0]] {
        let (pos_bits, stored_varyings) =
            emulate_full(&v_dec, bin.vertex.work_reg_count, &bank, &[[gx, gy, 0.0, 1.0]], &[], &vary_is_16);
        let pos = pos_bits.map(f32::from_bits);
        assert_eq!(pos, [gx * 2.0 - 1.0, 1.0 - gy * 2.0, 0.0, 1.0], "f32 position untouched");

        let (rgba_bits, _) =
            emulate_full(&f_dec, bin.fragment.work_reg_count, &bank, &[], &stored_varyings, &vary_is_16);
        let rgba = rgba_bits.map(f32::from_bits);
        let gain = (gy * 0.5 + 0.5).clamp(0.0, 1.0);
        let add = [0.0625f32, 0.125, 0.0, 0.0];
        for c in 0..4 {
            let tint_ref = c0[c] + (c1[c] - c0[c]) * gx;
            let scale_ref = if c < 3 { tint_ref * gain } else { tint_ref };
            let ref_f32 = (scale_ref + add[c]).clamp(0.0, 1.0);
            assert!(
                (rgba[c] - ref_f32).abs() <= 2e-3,
                "explicit f16 pixel ({gx},{gy}) ch {c}: got {} ref {} (delta={})",
                rgba[c],
                ref_f32,
                (rgba[c] - ref_f32).abs()
            );
        }
    }
}

#[test]
fn f32_only_shader_stays_100_percent_f32() {
    // User directive: NO automatic compiler f32 -> f16 narrowing!
    // Every all-f32 shader must stay 100% Bits32 with zero f16 ops or varyings.
    for (name, src) in [
        ("DRAW_QUAD", DRAW_QUAD),
        ("DRAW_COLOR", DRAW_COLOR),
        ("DRAW_TEXT", DRAW_TEXT),
        ("SLIDER_FLAT_GRADIENTS", SLIDER_FLAT_GRADIENTS),
    ] {
        let (bin, _) = compile_splash_mali(src).unwrap();
        assert!(
            bin.varyings.iter().all(|v| !v.is_f16),
            "{name}: all-f32 shader must have zero f16 varyings, got {:?}",
            bin.varyings
        );
        for (stage_name, stage) in [("VS", &bin.vertex), ("FS", &bin.fragment)] {
            let dec = decode_stream(stage.first_tag, &stage.code_bytes).unwrap();
            for (bi, (_, _, b)) in dec.iter().enumerate() {
                match b {
                    Bundle::Alu(a) => {
                        for op in [a.vmul, a.vadd, a.vlut].into_iter().flatten() {
                            assert_eq!(
                                op.reg_mode,
                                RegMode::Bits32,
                                "{name} {stage_name} bundle {bi}: unexpected non-Bits32 op {op:?}"
                            );
                            assert_eq!(
                                op.dest_override,
                                DestOverride::None,
                                "{name} {stage_name} bundle {bi}: unexpected dest_override on {op:?}"
                            );
                            assert!(
                                !op.mod1.half && !op.mod2.half && !op.mod1.rep_low && !op.mod1.rep_high && !op.mod2.rep_low && !op.mod2.rep_high,
                                "{name} {stage_name} bundle {bi}: unexpected half/rep modifier on {op:?}"
                            );
                        }
                    }
                    Bundle::Ldst(l) => {
                        for w in [l.op0, l.op1] {
                            assert!(
                                !matches!(w.op, LdstOp::LdVary16 | LdstOp::StVary16),
                                "{name} {stage_name} bundle {bi}: unexpected 16-bit varying op {w:?}"
                            );
                        }
                    }
                    Bundle::Tex(_) => {}
                }
            }
        }
    }
}

#[test]
fn explicit_f16_varyings_preserve_all_lanes_and_stride() {
    // 1. `draw_panel_surface`-style `facet: vec4f` + `tint: vec4h`:
    //    must preserve all 4 lanes `.x/.y/.z/.w` of `tint`, use stride 24 (16B + 8B),
    //    emit StVary16/LdVary16, and emulate all 4 lanes bit-exact!
    let panel_shader = r#"{
        geom: shader.vertex_buffer(vec2f, nil)
        vertex_pos: shader.vertex_position(vec4f)
        fb0: shader.fragment_output(0, vec4f)
        facet: shader.varying(vec4f)
        tint: shader.varying(vec4h)
        vertex: fn() {
            self.facet = vec4f(self.geom.x, self.geom.y, 0.5, 0.25)
            self.tint = vec4h(0.125h, 0.375h, 0.625h, 0.875h)
            self.vertex_pos = vec4f(self.geom.x, self.geom.y, 0.0, 1.0)
        }
        fragment: fn() {
            let scale = f16(self.facet.z + self.facet.w)
            self.fb0 = vec4f(
                f32(self.tint.x * scale),
                f32(self.tint.y * scale),
                f32(self.tint.z),
                f32(self.tint.w)
            )
        }
    }"#;
    let (bin, _) = compile_splash_mali(panel_shader).unwrap();
    assert_eq!(bin.varyings.len(), 2);
    assert_eq!((bin.varyings[0].slot, bin.varyings[0].lanes, bin.varyings[0].is_f16, bin.varyings[0].byte_offset), (1, 4, false, 0));
    assert_eq!((bin.varyings[1].slot, bin.varyings[1].lanes, bin.varyings[1].is_f16, bin.varyings[1].byte_offset), (2, 4, true, 16));
    assert_eq!(bin.varying_stride_bytes(), 24, "facet (16B Rgba32F) + tint (8B Rgba16F) = 24B stride");

    let v_dec = decode_stream(bin.vertex.first_tag, &bin.vertex.code_bytes).unwrap();
    let f_dec = decode_stream(bin.fragment.first_tag, &bin.fragment.code_bytes).unwrap();
    assert!(v_dec.iter().any(|(_, _, b)| matches!(b, Bundle::Ldst(l) if l.op0.op == LdstOp::StVary16 || l.op1.op == LdstOp::StVary16)));
    assert!(f_dec.iter().any(|(_, _, b)| matches!(b, Bundle::Ldst(l) if l.op0.op == LdstOp::LdVary16 || l.op1.op == LdstOp::LdVary16)));

    let mut bank = vec![0u8; bin.cbuf0_bytes.max(32) as usize];
    for (i, w) in [1.0f32, 1.0, 1.0, 0.0, 0.0, 0.0, 0.0, 0.0].iter().enumerate() {
        bank[i * 4..i * 4 + 4].copy_from_slice(&w.to_le_bytes());
    }
    let vary_is_16 = [false, false, true];
    let (_, stored) = emulate_full(&v_dec, bin.vertex.work_reg_count, &bank, &[[0.2, 0.4, 0.0, 1.0]], &[], &vary_is_16);
    assert_eq!(stored[2], [0.125, 0.375, 0.625, 0.875], "all 4 lanes .x/.y/.z/.w of vec4h tint preserved!");
    let (rgba_bits, _) = emulate_full(&f_dec, bin.fragment.work_reg_count, &bank, &[], &stored, &vary_is_16);
    let rgba = rgba_bits.map(f32::from_bits);
    // scale = 0.5 + 0.25 = 0.75: [0.125*0.75 = 0.09375, 0.375*0.75 = 0.28125, 0.625, 0.875] (all exact binary16!)
    assert_eq!(rgba, [0.09375, 0.28125, 0.625, 0.875]);

    // 2. Multi-varying shader: `uv: vec2f` + `a: vec2h` + `b: vec3h` + `c: vec4h` + flat `inst: vec4f`!
    //    Verifies `_mp_varyings` (f32) -> `_mp_flat` (u32) -> `_mp_varyings_f16` (f16) packing
    //    preserves every lane of `a` (2), `b` (3), `c` (4) with zero truncation or slot mixing!
    let multi_shader = r#"{
        geom: shader.vertex_buffer(vec2f, nil)
        vertex_pos: shader.vertex_position(vec4f)
        fb0: shader.fragment_output(0, vec4f)
        inst: shader.instance(vec4f)
        uv: shader.varying(vec2f)
        a: shader.varying(vec2h)
        b: shader.varying(vec3h)
        c: shader.varying(vec4h)
        vertex: fn() {
            self.uv = self.geom
            self.a = vec2h(0.0625h, 0.125h)
            self.b = vec3h(0.25h, 0.375h, 0.5h)
            self.c = vec4h(0.125h, 0.25h, 0.75h, 0.875h)
            self.vertex_pos = vec4f(self.geom.x, self.geom.y, 0.0, 1.0)
        }
        fragment: fn() {
            let r = f32(self.a.x + self.b.x + self.c.x) + self.uv.x + self.inst.x
            let g = f32(self.a.y + self.b.y + self.c.y) + self.uv.y + self.inst.y
            let bl = f32(self.b.z + self.c.z) + self.inst.z
            let al = f32(self.c.w) + self.inst.w
            self.fb0 = vec4f(r, g, bl, al)
        }
    }"#;
    let (mbin, _) = compile_splash_mali(multi_shader).unwrap();
    // 5 compacted hardware varying slots:
    //   slot 1: uv (2 f32, Perspective, offset 0, 8B)
    //   slot 2: inst (4 f32, Flat, offset 8, 16B)
    //   slot 3: f16 lanes 0..4 (a.xy + b.xy, 4 f16, Perspective, offset 24, 8B)
    //   slot 4: f16 lanes 4..8 (b.z + c.xyz, 4 f16, Perspective, offset 32, 8B)
    //   slot 5: f16 lane 8 (c.w, 1 f16, Perspective, offset 40, 2B -> padded stride 44B)
    assert_eq!(mbin.varyings.len(), 5, "expected 5 varying slots, got {:?}", mbin.varyings);
    assert_eq!((mbin.varyings[0].lanes, mbin.varyings[0].interp, mbin.varyings[0].is_f16), (2, VaryInterp::Perspective, false));
    assert_eq!((mbin.varyings[1].lanes, mbin.varyings[1].interp, mbin.varyings[1].is_f16), (4, VaryInterp::Flat, false));
    assert_eq!((mbin.varyings[2].lanes, mbin.varyings[2].interp, mbin.varyings[2].is_f16), (4, VaryInterp::Perspective, true));
    assert_eq!((mbin.varyings[3].lanes, mbin.varyings[3].interp, mbin.varyings[3].is_f16), (4, VaryInterp::Perspective, true));
    assert_eq!((mbin.varyings[4].lanes, mbin.varyings[4].interp, mbin.varyings[4].is_f16), (1, VaryInterp::Perspective, true));
    assert_eq!(mbin.varying_stride_bytes(), 44);

    let mv_dec = decode_stream(mbin.vertex.first_tag, &mbin.vertex.code_bytes).unwrap();
    let mf_dec = decode_stream(mbin.fragment.first_tag, &mbin.fragment.code_bytes).unwrap();
    let mut mbank = vec![0u8; mbin.cbuf0_bytes.max(32) as usize];
    for (i, w) in [1.0f32, 1.0, 1.0, 0.0, 0.0, 0.0, 0.0, 0.0].iter().enumerate() {
        mbank[i * 4..i * 4 + 4].copy_from_slice(&w.to_le_bytes());
    }
    let mut mv_is_16 = vec![false; 8];
    for v in &mbin.varyings {
        mv_is_16[v.slot as usize] = v.is_f16;
    }
    let attrs = [[0.25f32, 0.5, 0.0, 1.0], [0.0625, 0.125, 0.0625, 0.0625]];
    let (_, mstored) = emulate_full(&mv_dec, mbin.vertex.work_reg_count, &mbank, &attrs, &[], &mv_is_16);
    let (mrgba_bits, _) = emulate_full(&mf_dec, mbin.fragment.work_reg_count, &mbank, &[], &mstored, &mv_is_16);
    let mrgba = mrgba_bits.map(f32::from_bits);
    let exp = [
        (0.0625 + 0.25 + 0.125) + 0.25 + 0.0625, // 0.75
        (0.125 + 0.375 + 0.25) + 0.5 + 0.125,    // 1.375
        (0.5 + 0.75) + 0.0625,                   // 1.3125
        0.875 + 0.0625,                          // 0.9375
    ];
    assert_eq!(mrgba, exp, "multi-varying f16+f32+flat emulation must preserve all lanes exact");
}

#[test]
fn baremetal_boot_shaders_compile_midgard_within_register_budget() {
    use makepad_os_mali_midgard::shader_cache::MidgardShaderCache;
    use makepad_script::{id, LiveId, NoTrap};

    const SRC: &str = include_str!("../../../../../tools/run/boot/resources/baremetal_boot.splash");
    let mut host = ScriptVmHost::new(0i32, ());
    let mut vm = ScriptVm { host: host.host_context(), bx: Box::new(ScriptVmBase::new()) };
    vm.capture_errors();
    makepad_script::glyph_coverage::script_mod(&mut vm);
    let value = vm.eval(ScriptMod::new("", "baremetal_boot", "baremetal_boot.splash", 0, 0, SRC, &[]));
    let errors = vm.take_errors();
    assert!(errors.is_empty(), "baremetal_boot.splash eval errors: {errors:?}");
    let root = value.as_object().expect("baremetal_boot.splash root object");

    let path = std::env::temp_dir().join(format!("midgard-boot-{}", std::process::id()));
    let open = || MidgardShaderCache::open(COMPILER_ABI_VERSION, makepad_os_mali::GPU_ID_T860_R2P0, &path);
    let cold = open();
    let mut draws = Vec::new();
    for (name, key, expected_inst_words) in [
        ("boot_backdrop", id!(boot_backdrop), 0u16),
        ("boot_stars", id!(boot_stars), 8u16),
        ("boot_ring", id!(boot_ring), 12u16),
        ("boot_glyph", id!(boot_glyph), 14u16),
    ] {
        let shader = vm
            .heap()
            .value(root, key.into(), NoTrap)
            .as_object()
            .unwrap_or_else(|| panic!("missing shader `{name}` in baremetal_boot.splash"));
        let output = compile_draw_shader_ir_with(
            &mut vm,
            shader,
            &IrCompileOptions::new(ShaderBackend::Metal, false, false, false, false),
        );
        assert!(
            !output.has_errors,
            "{name} ShaderIR errors: {:?}",
            output.errors
        );
        let mut ir = output.ir.clone();
        let raw = cold.compile_or_lookup(&output, &mut ir, &vm)
            .unwrap_or_else(|e| panic!("{name} Midgard compile failed: {e}"));
        let bin = MaliDrawBinary::decode(&raw)
            .unwrap_or_else(|e| panic!("{name} MKPMAL1 decode failed: {e}"));
        assert_eq!(bin.encode().unwrap(), raw, "{name} MKPMAL1 roundtrip mismatch");
        assert_eq!(
            bin.instance_words, expected_inst_words,
            "{name} instance_words mismatch"
        );
        eprintln!(
            "[midgard] {name}: {} B | VS {} B, work_regs={} ({} lanes) | FS {} B, work_regs={} ({} lanes) | varyings={} ({} B)",
            raw.len(),
            bin.vertex.code_bytes.len(),
            bin.vertex.work_reg_count,
            u32::from(bin.vertex.work_reg_count) * 4,
            bin.fragment.code_bytes.len(),
            bin.fragment.work_reg_count,
            u32::from(bin.fragment.work_reg_count) * 4,
            bin.varyings.len(),
            bin.varying_stride_bytes(),
        );
        assert!(
            bin.vertex.work_reg_count <= 10,
            "{name} VS work_reg_count={} exceeded <= 10 (<= 40 scalar lanes) budget",
            bin.vertex.work_reg_count
        );
        assert!(
            bin.fragment.work_reg_count <= 10,
            "{name} FS work_reg_count={} exceeded <= 10 (<= 40 scalar lanes) budget",
            bin.fragment.work_reg_count
        );
        draws.push((output, raw));
    }
    assert_eq!(cold.stats().misses, draws.len());
    assert_eq!(cold.flush().unwrap(), draws.len());
    drop(cold);
    let warm = open();
    std::fs::remove_file(path).unwrap();
    for (output, raw) in &draws {
        assert_eq!(&warm.compile_or_lookup(output, &mut output.ir.clone(), &vm).unwrap(), raw);
    }
    assert_eq!((warm.stats().hits, warm.stats().misses), (draws.len(), 0));
}

/// The simplifier drops an operation that repeats or passes on an earlier value; blocks after
/// the one it was in still read that value.
#[test]
fn a_dropped_operation_keeps_its_value_in_later_blocks() {
    type Emit = fn(&mut MirProg, [VReg; 4], VReg) -> f32;
    fn binary(op: AluOp, dst: VReg, a: VReg, b: VReg) -> MirOp {
        MirOp::Binary { op, dst, a, b, mod_a: SrcMod::NONE, mod_b: SrcMod::NONE, outmod: OutMod::None }
    }
    // Each writes `dst` from `v` = [0.5, 0.75, 1.0, 0.25] and returns its value.
    let cases: [(&str, Emit); 8] = [
        ("times one", |p, v, dst| {
            let one = p.vreg();
            p.push(MirOp::Const { dst: one, bits: 1f32.to_bits() });
            p.push(binary(AluOp::Fmul, dst, v[0], one));
            0.5
        }),
        ("plus zero", |p, v, dst| {
            let zero = p.vreg();
            p.push(MirOp::Const { dst: zero, bits: 0 });
            p.push(binary(AluOp::Fadd, dst, zero, v[1]));
            0.75
        }),
        ("copy", |p, v, dst| { p.push(MirOp::Mov { dst, src: v[1] }); 0.75 }),
        ("repeated binary", |p, v, dst| {
            for dst in [p.vreg(), dst] {
                p.push(binary(AluOp::Fadd, dst, v[0], v[3]));
            }
            0.75
        }),
        ("repeated immediate", |p, v, dst| {
            for dst in [p.vreg(), dst] {
                p.push(MirOp::BinaryImm { op: AluOp::Fmul, dst, a: v[0], mod_a: SrcMod::NONE, imm_bits: 0.5f32.to_bits(), outmod: OutMod::None });
            }
            0.25
        }),
        ("repeated unary", |p, v, dst| {
            for dst in [p.vreg(), dst] {
                p.push(MirOp::Unary { op: AluOp::Frcp, dst, src: v[0], mod1: SrcMod::NONE, outmod: OutMod::None });
            }
            2.0
        }),
        ("repeated load", |p, _, dst| {
            p.push(MirOp::LoadVaryVec4 { dsts: [None, Some(dst), None, None], vary_index: 1, interp: VaryInterp::Flat, prec: MirPrecision::F32 });
            0.75
        }),
        ("select of equals", |p, v, dst| { p.push(MirOp::Select { dst, cond: v[2], a: v[3], b: v[3] }); 0.25 }),
    ];
    for (name, emit) in cases {
        for taken in [0.0f32, 1.0] {
            let mut fs = MirProg::default();
            let v: [_; 4] = core::array::from_fn(|_| fs.vreg());
            fs.push(MirOp::LoadVaryVec4 { dsts: v.map(Some), vary_index: 1, interp: VaryInterp::Flat, prec: MirPrecision::F32 });
            let cond = fs.vreg();
            fs.push(MirOp::LoadVaryVec4 { dsts: [Some(cond), None, None, None], vary_index: 2, interp: VaryInterp::Flat, prec: MirPrecision::F32 });
            let (dst, out, end) = (fs.vreg(), fs.vreg(), fs.label());
            let value = emit(&mut fs, v, dst);
            fs.push(MirOp::Mov { dst: out, src: v[2] });
            fs.push(MirOp::BranchIf { cond, jump_if_zero: true, target: end });
            fs.push(binary(AluOp::Fadd, out, dst, v[2]));
            fs.push(MirOp::Label(end));
            fs.push(MirOp::FragWriteOut { rgba: [Some(out), Some(dst), Some(v[1]), Some(dst)] });
            let stage = pack_program(&fs).unwrap();
            let code = decode_stream(stage.first_tag, &stage.code_bytes).unwrap();
            let rgba = emulate(&code, stage.work_reg_count, &[], &[], &[[0.0; 4], [0.5, 0.75, 1.0, 0.25], [taken; 4]]).map(f32::from_bits);
            assert_eq!(rgba, [1.0 + taken * value, value, 0.75, value], "{name}, branch {taken}");
        }
    }
}

/// The desk's window surfaces from their own sources: an opaque child stays opaque in its window,
/// under the rim and wherever the rounded edge does not cut it.
#[test]
fn window_surfaces_keep_the_alpha_of_their_child() {
    let (types, quad) = DRAW_QUAD.split_once("\n{\n").unwrap();
    let quad = quad.split_once("    fragment: fn()").unwrap().0;
    let edge = include_str!("../../../../../apps/wm/src/window_frame.rs")
        .split_once("    let window_sd = fn").unwrap().1.split_once("\n    // A window's drop shadow").unwrap().0
        .replace("mod.draw.window_edge = fn", "let window_edge = fn")
        .replace("mod.draw.window_sd = window_sd", "").replace("mod.draw.window_cut = window_cut", "");
    let pixel = |source: &'static str, head: &str| {
        source.split_once(head).unwrap().1.split_once("pixel: fn() {").unwrap().1.split_once("\n        }\n").unwrap().0
    };
    let bytes = |f: &[f32]| f.iter().flat_map(|f| f.to_le_bytes()).collect::<Vec<u8>>();
    let size = [851.0f32, 591.0];
    for (name, texture, pixel) in [
        ("DrawDomain", "tex", pixel(include_str!("../../../../../apps/wm/src/domain_view.rs"), "mod.widgets.DrawDomain =")),
        ("DrawWindowSurface", "image", pixel(include_str!("../../../../../apps/wm/src/desk/phone.rs"), "mod.draw.DrawWindowSurface =")),
    ] {
        let (bin, _) = compile_splash_mali(&format!("{types}
            use mod.shader.depth_clip
            let window_sd = fn{edge}
            {{
                {quad}
                {texture}: shader.texture_2d(float)
                fade: shader.instance(f32) light: shader.instance(f32)
                crop_origin: shader.instance(vec2f) crop_span: shader.instance(vec2f)
                tex_px: shader.instance(vec2f) expect_px: shader.instance(vec2f)
                radius: shader.instance(f32) rim: shader.instance(vec2f) depth_clip: shader.instance(f32)
                window_edge: window_edge window_cut: window_cut
                pixel: fn() {{{pixel}
                }}
                fragment: fn() {{ self.fb0 = depth_clip(self.world, self.pixel(), self.depth_clip) }}
            }}")).unwrap_or_else(|e| panic!("{name}: {e}"));
        let vs = decode_stream(bin.vertex.first_tag, &bin.vertex.code_bytes).unwrap();
        let fs = decode_stream(bin.fragment.first_tag, &bin.fragment.code_bytes).unwrap();

        // Identity transforms and an open clip: only the varyings matter here.
        let (mut pass, mut list) = ([0.0f32; 36], [0.0f32; 24]);
        for i in [0, 5, 10, 15] { (pass[i], pass[16 + i], list[i]) = (1.0, 1.0, 1.0); }
        (list[18], list[19]) = (4096.0, 4096.0);
        let (pass, list, call) = (bytes(&pass), bytes(&list), bytes(&[0.0; 4]));
        let mut blocks: [&[u8]; block::COUNT] = [&[]; block::COUNT];
        for (at, data) in [(block::PASS, &pass), (block::DRAW_CALL, &call), (block::DRAW_LIST, &list)] {
            blocks[usize::from(at)] = data;
        }
        let mut bank = bin.pack_bank(&bin.bank_copies(), &blocks, &[size]).unwrap();
        bank.resize(bank.len().next_multiple_of(16), 0);

        let shade = |at: [f32; 2], fade: f32, radius: f32, rim: [f32; 2], child: [f32; 4]| {
            let mut inst = vec![0.0f32; bin.instance_words as usize];
            for f in &bin.instance {
                let v: &[f32] = match f.name.to_string().as_str() {
                    "rect_size" | "tex_px" | "expect_px" => &size,
                    "draw_clip" => &[0.0, 0.0, 4096.0, 4096.0],
                    "crop_span" => &[1.0, 1.0],
                    "light" | "depth_clip" => &[1.0],
                    "fade" => &[fade],
                    "radius" => &[radius],
                    "rim" => &rim,
                    _ => &[],
                };
                inst[f.offset as usize..][..v.len()].copy_from_slice(v);
            }
            let mut attrs = vec![[at[0] / size[0], at[1] / size[1], 0.0, 1.0]];
            attrs.extend(inst.chunks(4).map(|c| core::array::from_fn(|i| c.get(i).copied().unwrap_or(0.0))));
            let varyings = emulate_full(&vs, bin.vertex.work_reg_count, &bank, &attrs, &[], &[]).1;
            // A pixel is a point: `p.x` moves by one along x, `p.y` along y.
            let texel = |t: &TexBundle, input: [f32; 4]| match t.op {
                TexOp::Dfdx => [f32::from((input[0] - at[0]).abs() < 0.01); 4],
                TexOp::Dfdy => [f32::from((input[0] - at[1]).abs() < 0.01); 4],
                _ => child,
            };
            emulate_textured(&fs, bin.fragment.work_reg_count, &bank, &[], &varyings, &[], &texel).0.map(f32::from_bits)
        };
        // On the outermost pixel `window_edge` covers this much of the child.
        let cover = 0.5 + 0.5 / 2f32.sqrt();
        for child in [[0.1f32, 0.25, 0.5, 1.0], [0.1, 0.2, 0.3, 0.6]] {
            for fade in if name == "DrawDomain" { &[1.0f32, 0.5][..] } else { &[1.0] } {
                let faded = child.map(|c| c * fade);
                for (radius, rim) in [(0.0, [0.0; 2]), (12.0, [0.0; 2]), (12.0, [0.75, 0.25])] {
                    let edge = [rim[0], rim[0], rim[0], 1.0].iter().zip(faded).map(|(l, c)| l * rim[1] + c * cover * (1.0 - rim[1])).collect::<Vec<_>>();
                    let edge = if radius > 0.0 { edge } else { faded.to_vec() };
                    let corner = if radius > 0.0 { [0.0; 4] } else { faded };
                    for (at, want) in [([400.5, 300.5], &faded[..]), ([0.5, 300.5], &edge), ([0.25, 0.5], &corner)] {
                        let got = shade(at, *fade, radius, rim, child);
                        assert!(got.iter().zip(want).all(|(a, b)| (a - b).abs() < 1e-4),
                            "{name} at {at:?}, fade {fade}, radius {radius}, rim {rim:?}: {got:?} != {want:?}");
                    }
                }
            }
        }
    }
}

/// Where the two triangles of a quad meet, the pixel derivatives a shader reads can be zero. A
/// switch that takes its edge width from them gets hard steps there; one drawn at the density of
/// its pass is as smooth as elsewhere, and reads no neighbour.
#[test]
fn a_switch_at_the_density_of_its_pass_is_smooth_without_neighbours() {
    let between = |src: &'static str, from: &str, to: &str| src.split_once(from).unwrap().1.split_once(to).unwrap().0;
    let quad = between(include_str!("../../../../../draw/src/shader/draw_quad.rs"), "do #(DrawQuad::script_shader(vm)){", "\n    }\n");
    let sdf = include_str!("../../../../../draw/src/shader/sdf.rs").split_once("script_mod! {").unwrap().1.trim_end().strip_suffix('}').unwrap();
    let types = DRAW_QUAD.split_once("\n{\n").unwrap().0;
    let size = [56.0f32, 32.0];
    let compile = |viewport: &str| compile_splash_mali(&format!(r#"
        {sdf}
        use mod.sdf.*
        use mod.shader.*
        {types}
        mod.draw = {{DrawCallUniforms: DrawCallUniforms DrawPassUniforms: DrawPassUniforms DrawListUniforms: DrawListUniforms}}
        use mod.draw
        let geom = {{QuadVertex: QuadVertex QuadGeom: nil}}
        {{
            rect_pos: instance(vec2f) rect_size: instance(vec2f) draw_clip: instance(vec4f)
            depth_clip: instance(f32) draw_depth: instance(f32) pad1: instance(f32) pad2: instance(f32),
            {quad}
            pixel: fn(){{
                let sdf = {viewport}
                let c = self.rect_size * 0.5
                sdf.box(c.x - 22.0, c.y - 12.0, 44.0, 24.0, 6.0)
                sdf.fill_keep(vec4(0.2, 0.2, 0.2, 1.0))
                sdf.stroke(vec4(0.6, 0.6, 0.6, 1.0), 1.0)
                sdf.circle(c.x + 10.0, c.y, 9.1)
                sdf.fill(vec4(1.0, 1.0, 1.0, 1.0))
                return sdf.result
            }}
        }}
    "#)).unwrap().0;
    // Every pixel of the switch, with the derivatives of a whole pixel quad and with none.
    let render = |bin: &MaliDrawBinary, step: f32| {
        let vs = decode_stream(bin.vertex.first_tag, &bin.vertex.code_bytes).unwrap();
        let fs = decode_stream(bin.fragment.first_tag, &bin.fragment.code_bytes).unwrap();
        let bytes = |f: &[f32]| f.iter().flat_map(|f| f.to_le_bytes()).collect::<Vec<u8>>();
        let (mut pass, mut list) = ([0.0f32; 36], [0.0f32; 24]);
        for i in [0, 5, 10, 15] { (pass[i], pass[16 + i], list[i]) = (1.0, 1.0, 1.0); }
        pass[32] = 1.0;
        (list[18], list[19]) = (4096.0, 4096.0);
        let (pass, list, call) = (bytes(&pass), bytes(&list), bytes(&[0.0; 4]));
        let mut blocks: [&[u8]; block::COUNT] = [&[]; block::COUNT];
        for (at, data) in [(block::PASS, &pass), (block::DRAW_CALL, &call), (block::DRAW_LIST, &list)] {
            blocks[usize::from(at)] = data;
        }
        let mut bank = bin.pack_bank(&bin.bank_copies(), &blocks, &[]).unwrap();
        bank.resize(bank.len().next_multiple_of(16), 0);
        let mut inst = vec![0.0f32; bin.instance_words as usize];
        for f in &bin.instance {
            let v: &[f32] = match f.name.to_string().as_str() {
                "rect_size" => &size,
                "draw_clip" => &[0.0, 0.0, 4096.0, 4096.0],
                _ => &[],
            };
            inst[f.offset as usize..][..v.len()].copy_from_slice(v);
        }
        (0..size[0] as u32 * size[1] as u32).map(|i| {
            let at = [(i % size[0] as u32) as f32 + 0.5, (i / size[0] as u32) as f32 + 0.5];
            let mut attrs = vec![[at[0] / size[0], at[1] / size[1], 0.0, 1.0]];
            attrs.extend(inst.chunks(4).map(|c| core::array::from_fn(|i| c.get(i).copied().unwrap_or(0.0))));
            let varyings = emulate_full(&vs, bin.vertex.work_reg_count, &bank, &attrs, &[], &[]).1;
            let texel = |t: &TexBundle, input: [f32; 4]| match t.op {
                TexOp::Dfdx => [if (input[0] - at[0]).abs() < 0.01 { step } else { 0.0 }; 4],
                TexOp::Dfdy => [if (input[0] - at[1]).abs() < 0.01 { step } else { 0.0 }; 4],
                op => panic!("{op:?}"),
            };
            emulate_textured(&fs, bin.fragment.work_reg_count, &bank, &[], &varyings, &[], &texel).0.map(f32::from_bits)
        }).collect::<Vec<_>>()
    };
    let soft = |image: &[[f32; 4]]| image.iter().filter(|p| p[3] > 0.02 && p[3] < 0.98).count();

    let derived = compile("Sdf2d.viewport(self.pos * self.rect_size)");
    let (whole, seam) = (render(&derived, 1.0), render(&derived, 0.0));
    assert!(soft(&whole) > 20 && soft(&seam) == 0, "what the seam does to it: {} and {} soft pixels", soft(&whole), soft(&seam));

    let exact = compile("Sdf2d.viewport_px(self.pos * self.rect_size, self.draw_pass.dpi_factor)");
    let image = render(&exact, 0.0);
    assert!(soft(&image) > 20, "{} soft pixels", soft(&image));
    assert_eq!(image, render(&exact, 1.0), "the same on the seam");
    // The same upside down and, short of the knob, from either end: no notch, no doubled edge.
    let (w, h) = (size[0] as usize, size[1] as usize);
    for y in 0..h {
        for x in 0..w {
            let near = |a: [f32; 4], b: [f32; 4]| a.iter().zip(b).all(|(a, b)| (a - b).abs() < 1e-3);
            assert!(near(image[y * w + x], image[(h - 1 - y) * w + x]), "{x},{y}");
            assert!(x > 7 || near(image[y * w + x], image[y * w + w - 1 - x]), "{x},{y}");
        }
    }
    let px = |x: usize, y: usize| image[y * w + x];
    assert!(px(37, 16).iter().all(|c| *c > 0.99) && px(0, 0) == [0.0; 4], "{:?} {:?}", px(37, 16), px(0, 0));
}

/// The glass of a GPU without backdrop blur samples nothing and stays a short program: the dock
/// draws it over a large part of the screen in every frame of a desktop in motion.
#[test]
fn glass_without_a_backdrop_is_a_short_program_that_samples_nothing() {
    let between = |src: &'static str, from: &str, to: &str| src.split_once(from).unwrap().1.split_once(to).unwrap().0;
    let gauss = include_str!("../../../../../widgets/core/src/gauss_view.rs");
    let quad = between(include_str!("../../../../../draw/src/shader/draw_quad.rs"), "do #(DrawQuad::script_shader(vm)){", "\n    }\n");
    let sdf = include_str!("../../../../../draw/src/shader/sdf.rs").split_once("script_mod! {").unwrap().1.trim_end().strip_suffix('}').unwrap();
    let flat = between(gauss.split_once("mod flat {").unwrap().1, "mod.widgets._GlassDevice = {", "\n            }\n        }\n    }\n");
    let glass = between(gauss, "draw_bg +: {\n            scene_texture", "\n        }\n    }\n")
        .replace("mix(theme.color_bg_app, theme.color_text, 0.30)", "#888")
        .replace("..mod.widgets._GlassDevice", flat);
    let types = DRAW_QUAD.split_once("\n{\n").unwrap().0;
    let (bin, _) = compile_splash_mali(&format!(r#"
        {sdf}
        use mod.sdf.*
        use mod.shader.*
        {types}
        mod.draw = {{DrawCallUniforms: DrawCallUniforms DrawPassUniforms: DrawPassUniforms DrawListUniforms: DrawListUniforms}}
        use mod.draw
        let geom = {{QuadVertex: QuadVertex QuadGeom: nil}}
        mod.draw.Q = {{
            rect_pos: instance(vec2f) rect_size: instance(vec2f) draw_clip: instance(vec4f)
            depth_clip: instance(f32) draw_depth: instance(f32) pad1: instance(f32) pad2: instance(f32),
            {quad}
        }}
        {{ ..mod.draw.Q
            scene_texture{glass}
        }}
    "#)).unwrap();
    let code = decode_stream(bin.fragment.first_tag, &bin.fragment.code_bytes).unwrap();
    assert!(!code.iter().any(|(_, _, b)| matches!(b, Bundle::Tex(_))), "a texture is sampled");
    assert!(code.len() <= 120, "{} bundles", code.len());
}

/// The shaders that cover a desktop's windows and a page, as a GPU without backdrop blur and
/// with SDF text registers them. A draw whose program does not fit is dropped, and the pixels of
/// a window cost its bundles in every frame it moves in.
#[test]
fn window_and_page_shaders_fit_midgard_with_room_to_spare() {
    fn between(src: &'static str, from: &str, to: &str) -> &'static str {
        src.split_once(from).unwrap_or_else(|| panic!("no {from}")).1.split_once(to).unwrap_or_else(|| panic!("no end of {from}")).0
    }
    let gauss = include_str!("../../../../../widgets/core/src/gauss_view.rs");
    let flat = gauss.split_once("mod flat {").unwrap().1;
    let lean = include_str!("../../../../../apps/wm/src/device_shaders.rs").split_once("mod lean {").unwrap().1;
    let frame = include_str!("../../../../../apps/wm/src/window_frame.rs");
    let phone = include_str!("../../../../../apps/wm/src/desk/phone.rs");
    let web = include_str!("../../../../../libs/web/renderer/src/draw_web_box.rs");
    let text = include_str!("../../../../../draw/src/shader/draw_text.rs");
    let sdf = include_str!("../../../../../draw/src/shader/sdf.rs").split_once("script_mod! {").unwrap().1.trim_end().strip_suffix('}').unwrap();
    let quad = between(include_str!("../../../../../draw/src/shader/draw_quad.rs"), "do #(DrawQuad::script_shader(vm)){", "\n    }\n");
    let coverage = include_str!("../../../../../platform/script/resources/glyph_coverage.splash");
    let edge = between(frame, "    let window_sd = fn", "\n    // A window's drop shadow");
    let draw_text = between(text, "do #(DrawText::script_shader(vm)){", "\n    }\n}")
        .replace("#(f32::EPSILON * 4.0)", "0.0000005").replace("color: #fff", "color: instance(vec4f)");
    let text_override = between(text.split_once("mod sdf_only {").unwrap().1, "mod.draw._DrawTextOverride = ", "\n        }\n    }");
    let glass = between(gauss, "draw_bg +: {\n            scene_texture", "\n        }\n    }\n")
        .replace("mix(theme.color_bg_app, theme.color_text, 0.30)", "#888");
    let glass_device = between(flat, "mod.widgets._GlassDevice = {", "\n            }\n        }\n    }\n");
    let types = DRAW_QUAD.split_once("\n{\n").unwrap().0;
    let shared = format!(r#"
        mod.glyph_coverage = {{}}
        {coverage}
        {sdf}
        use mod.sdf.*
        use mod.shader.*
        {types}
        mod.draw = {{DrawCallUniforms: DrawCallUniforms DrawPassUniforms: DrawPassUniforms DrawListUniforms: DrawListUniforms}}
        mod.widgets = {{}}
        use mod.draw
        let geom = {{QuadVertex: QuadVertex QuadGeom: nil}}
        mod.draw.DrawQuad = {{
            rect_pos: instance(vec2f) rect_size: instance(vec2f) draw_clip: instance(vec4f)
            depth_clip: instance(f32) draw_depth: instance(f32) pad1: instance(f32) pad2: instance(f32),
            {quad}
        }}
        let window_sd = fn{edge}
    "#);
    let webs = format!(r#"
        mod.draw._DrawTextOverride = {text_override}
        mod.draw.DrawText = {{
            rect_pos: instance(vec2f) rect_size: instance(vec2f) draw_clip: instance(vec4f)
            depth_clip: instance(f32) glyph_depth: instance(f32) texture_index: instance(f32)
            char_index: instance(f32) atlas_min: instance(vec2f) atlas_max: instance(vec2f)
            baseline_y: instance(f32) atlas_plane: instance(f32) aa_2x2: instance(f32)
            aa_4x4: instance(f32) stem_darken: instance(f32) stem_darken_max: instance(f32),
            {draw_text}
        }}
        mod.draw.DrawWebBox = {{{}
        }}
        mod.draw.DrawWebTexture = {{
            xf_abcd: instance(vec4f) xf_txty_op: instance(vec4f) tile: instance(vec4f) pitch: instance(vec2f)
            src_size: instance(vec2f) src_premul: instance(f32) flip_y: instance(f32) nearest: instance(f32)
            radii: instance(vec4f) box_rect: instance(vec4f) clip_rect: instance(vec4f) clip_radii: instance(vec4f)
            filter_enabled: instance(f32) filter_r: instance(vec4f) filter_g: instance(vec4f) filter_b: instance(vec4f)
            filter_a: instance(vec4f) filter_bias: instance(vec4f),
            {}
        }}
    "#, between(web, "do #(DrawWebBox::script_shader(vm)){", "\n    }\n").replace("#(f32::MAX)", "3.4028234e38"),
        between(web, "do #(DrawWebTexture::script_shader(vm)){", "\n    }\n"));
    let glasses = format!("mod.draw.Glass = {{ {glass_device}\n ..mod.draw.DrawQuad\n scene_texture{} }}\n", glass.replace("..mod.widgets._GlassDevice", ""));
    let wm = |device: &str, src: &'static str, head: &str| {
        let body = between(src, head, "\n    }\n").replace(&format!("..mod.draw.{device},"), &format!("..mod.draw.{device}, window_sd: window_sd,"));
        let device_body = if device.is_empty() { "" } else { between(lean, &format!("mod.draw.{device} = {{"), "\n        }\n") };
        if device.is_empty() { format!("{{{body}\n}}") } else { format!("mod.draw.{device} = {{{device_body}\n}}\n{{{body}\n}}") }
    };
    let preset = |name: &str, device: &str| {
        let own = between(gauss, &format!("mod.widgets.{name} = mod.widgets.GaussRoundedView{{\n        draw_bg +: {{"), "\n        }\n    }\n")
            .replace(&format!("..mod.widgets.{device}"), "");
        let device = between(flat, &format!("mod.widgets.{device} = {{"), "\n            }\n");
        format!("{glasses}{{ {device}\n {own},\n ..mod.draw.Glass }}")
    };
    let web_text = format!("{webs}{{ {}\n filter_enabled: instance(f32) filter_r: instance(vec4f) filter_g: instance(vec4f)
            filter_b: instance(vec4f) filter_a: instance(vec4f) filter_bias: instance(vec4f) xf_abcd: instance(vec4f)
            run_offset: instance(vec2f) run_clip: instance(vec4f),
            {}\n }}", between(web.split_once("mod atlas_only {").unwrap().1, "mod.draw._WebTextDevice = {", "\n            }\n        }\n"),
        between(web, "do #(DrawWebText::script_shader(vm)){", "\n    }\n").replace("..mod.draw._WebTextDevice,", ""));

    // The page's light shaders: each keeps all or half of the GPU's threads (4 and 8 registers).
    let nv12 = include_str!("../../../../../libs/web/renderer/src/draw_web_nv12.rs");
    let layers = include_str!("../../../../../libs/web/renderer/src/layers.rs");
    let color = include_str!("../../../../../draw/src/shader/video_color.rs").split_once("script_mod! {").unwrap().1.rsplit_once("\n}\n").unwrap().0;
    let light = |src: &'static str, name: &str, fields: &str| format!("{{ {fields},\n{}\n}}",
        between(src, &format!("do #({name}::script_shader(vm)){{"), "\n    }\n").replace("color: vec4(0.0, 0.0, 0.0, 0.0)", "").replace("radii: vec4(0.0, 0.0, 0.0, 0.0)", "").replace("opacity: 1.0", ""));
    let solid = light(web, "DrawWebSolid", "color: instance(vec4f)");
    let layer = light(layers, "DrawWebLayerPlain", "opaque: 0.0");
    let video_fields = "nv12_size: instance(vec2f) planar: instance(f32) chroma_full: instance(f32) yuv_r: instance(vec4f) yuv_g: instance(vec4f) yuv_b: instance(vec4f)";
    let text_fields = "color: instance(vec4f) run_offset: instance(vec2f)";
    let video = format!("{color}\nmod.draw.DrawWebNv12 = {{ planar_bytes{} }}\n{}",
        between(nv12, "        planar_bytes", "        nv12_color: fn"), light(nv12, "DrawWebNv12Plain", video_fields));

    // A desk shader with its fields as the instances its Rust struct makes them.
    let desktop = include_str!("../../../../../apps/wm/src/desktop.rs");
    let chrome = |head: &str| wm("", desktop, head).lines().map(|line| match line.trim().split_once(": ") {
        Some((_, "MacCaption.None")) => "caption: instance(0.0)\n".into(),
        Some((field, value)) if value.starts_with('#') => format!("{field}: instance(vec4f)\n"),
        Some((field, value)) if value.parse::<f32>().is_ok() => format!("{field}: instance({value})\n"),
        _ => format!("{line}\n"),
    }).collect::<String>();
    // The caption's enum lives in the WM: its arms, as the numbers they are.
    let caption = chrome("do #(DrawMacCaption::script_shader(vm)) {")
        .replace("match self.caption {", "").replace("_ => {}\n            }", "")
        .replace("MacCaption.Close => {", "if self.caption == 1.0 {").replace("MacCaption.Minimize => {", "if self.caption == 2.0 {")
        .replace("MacCaption.Maximize => {", "if self.caption == 3.0 {");

    // Bundles, work registers and live 32-bit lanes (of 64) a program may reach.
    for (name, source, bundles, regs, lanes) in [
        ("DrawWindowShadow", wm("_WindowShadowDevice", frame, "do #(DrawWindowShadow::script_shader(vm)) {"), 80, 4, 16),
        ("DrawWindowSurface", wm("", phone, "do #(DrawWindowSurface::script_shader(vm)) {"), 100, 8, 24),
        ("DrawPhoneApp", wm("_PhoneAppDevice", phone, "do #(DrawPhoneApp::script_shader(vm)) {"), 190, 8, 32),
        ("DrawDomain", wm("", include_str!("../../../../../apps/wm/src/domain_view.rs"), "do #(DrawDomain::script_shader(vm)){"), 130, 4, 16),
        ("DrawDesktopChrome", chrome("do #(DrawDesktopChrome::script_shader(vm)) {"), 210, 6, 20),
        ("DrawMacCaption", caption, 350, 12, 44),
        ("RippleLensRoundedView", preset("RippleLensRoundedView", "_RippleGlassDevice"), 160, 8, 32),
        ("GaussGradientRoundedView", preset("GaussGradientRoundedView", "_GradientGlassDevice"), 130, 8, 32),
        ("DrawWebBox", format!("{webs}{{..mod.draw.DrawWebBox, ..mod.draw.DrawQuad}}"), 2900, 16, 63),
        ("DrawWebTexture", format!("{webs}{{..mod.draw.DrawWebTexture, ..mod.draw.DrawQuad}}"), 1450, 9, 36),
        ("DrawWebText", web_text, 800, 9, 36),
        ("DrawWebSolid", solid.clone(), 4, 4, 8),
        ("DrawWebSolidOpaque", format!("mod.draw.DrawWebSolid = {solid}\n{}", light(web, "DrawWebSolidOpaque", "opaque: 1.0")), 4, 4, 8),
        ("DrawWebRoundedFill", light(web, "DrawWebRoundedFill", "color: instance(vec4f) radii: instance(vec4f)"), 34, 4, 16),
        ("DrawWebImagePlain", light(web, "DrawWebImagePlain", "opacity: instance(f32) flip_y: instance(f32)"), 12, 4, 16),
        ("DrawWebTextPlain", format!("{webs}{}", light(web, "DrawWebTextPlain", text_fields)), 125, 8, 32),
        ("DrawWebLayerPlain", layer.clone(), 8, 4, 16),
        ("DrawWebLayerOpaque", format!("mod.draw.DrawWebLayerPlain = {layer}\n{}", light(layers, "DrawWebLayerOpaque", "opaque: 1.0")), 8, 4, 16),
        ("DrawWebNv12Plain", video, 125, 4, 16),
    ] {
        let at = with_splash_ir(&format!("{shared}{source}"), |output, vm| {
            let mut ir = output.ir.clone();
            let info = makepad_shader::shader_ir_draw::build_sass_entries(output, &mut ir, vm)?;
            let f = makepad_os_mali_midgard::compile_draw(&ir, &info)?.fragment;
            Ok((f.bundle_count as usize, f.work_reg_count as usize, f.peak_live_lanes as usize))
        }).unwrap_or_else(|e| panic!("{name}: {e}"));
        assert!(at.0 <= bundles && at.1 <= regs && at.2 <= lanes, "{name}: {at:?} is over ({bundles}, {regs}, {lanes})");
    }
}
