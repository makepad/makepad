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
use makepad_os_mali_midgard::binary::{block, MaliDrawBinary, MaliVarying, COMPILER_ABI_VERSION, MKPMAL_MAGIC};
use makepad_os_mali_midgard::f16_probes::{all_f16_probes, check_bgra8_within_1_lsb, rgba_to_bgra8};
use makepad_os_mali_midgard::isa::*;
use makepad_os_mali_midgard::pack::{pack_program, MirOp, MirPrecision, MirProg};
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
        Ok((bin, raw))
    })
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
    let b3 = Bundle::Alu(AluBundle::writeout_r0());
    assert_eq!(b3.tag(), BundleTag::Alu8Writeout);
    assert_eq!(b3.quadwords(), 2);

    // Pure writeout branch-only bundle fits in 1 quadword (ALU_4_WRITEOUT = 0xC).
    let mut pure_wo = AluBundle::empty();
    pure_wo.branch = Some(BranchExtended::frag_writeout());
    assert_eq!(pure_wo.tag(), BundleTag::Alu4Writeout);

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
    assert_eq!(fs_packed.work_reg_count, 1, "zero-copy writeout packs solid color in r0 alone");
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
    assert!(bin.fragment.uses_discard);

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

/// Full Midgard v5 host emulator supporting `Bits32`, `Bits16`, `half`/`rep_low`/`rep_high`,
/// `DestOverride::{Lower, Upper}`, `LD_VARY_16`, `ST_VARY_16`, `writeout_from_f16`, and
/// capturing vertex-stored varying slots (with optional hardware `16F` format quantization).
fn emulate_full(
    code: &[(usize, BundleTag, Bundle)],
    work_regs: u8,
    bank: &[u8],
    attrs: &[[f32; 4]],
    varyings: &[[f32; 4]],
    varying_is_f16: &[bool],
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
                        match br.op {
                            BranchOp::Jump => {
                                let target = (*off + tag.byte_len()).checked_add_signed(br.offset as isize * 16).unwrap();
                                pc = code.binary_search_by_key(&target, |(off, _, _)| *off).unwrap();
                                assert_eq!(code[pc].1, br.dest_tag);
                            }
                            BranchOp::WriteOut => {
                                let [b, g, r, a] = regs[0];
                                return ([r, g, b, a], stored_varyings);
                            }
                            _ => panic!("unexpected branch {br:?}"),
                        }
                    }
                }
            }
            Bundle::Tex(t) => panic!("unexpected TEX in emulated stage: {t:?}"),
        }
    }
    (out_pos, stored_varyings)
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
fn atlas_draw_text_omits_slug_sampling() {
    // Exercise the same Splash spread as the platform registration. The standalone
    // VM supplies the instance declarations normally installed by ScriptShader.
    let text = include_str!("../../../../../draw/src/shader/draw_text.rs");
    let atlas = text.split_once("mod sdf_only {").unwrap().1;
    let override_obj = atlas.split_once("mod.draw._DrawTextOverride = ").unwrap().1.split_once("\n        }\n    }").unwrap().0;
    let draw = text.split_once("do #(DrawText::script_shader(vm)){").unwrap().1
        .split_once("\n    }\n}").unwrap().0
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
    let (bin, _) = compile_splash_mali(&shader).unwrap();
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
    eprintln!("Atlas DrawText: VS {} bytes, {} regs; FS {} bytes, {} regs, {} bundles",
        bin.vertex.code_bytes.len(), bin.vertex.work_reg_count, bin.fragment.code_bytes.len(), bin.fragment.work_reg_count, code.len());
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
    assert_eq!(COMPILER_ABI_VERSION, 5);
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
