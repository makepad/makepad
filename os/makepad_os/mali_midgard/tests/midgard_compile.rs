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
use makepad_os_mali_midgard::binary::{block, MaliDrawBinary, MKPMAL_MAGIC};
use makepad_os_mali_midgard::isa::*;
use makepad_os_mali_midgard::pack::{pack_program, MirOp, MirProg};
use makepad_script::shader_backend::ShaderBackend;
use makepad_script::shader_ir_draw::{compile_draw_shader_ir_with, IrCompileOptions};
use makepad_script::{ScriptMod, ScriptVm, ScriptVmBase, ScriptVmHost};

/// Evaluate a Splash draw shader object, compile to `ShaderIr`, run `MaliDrawBinary::compile_dialect`,
/// and decode back through `MaliDrawBinary::decode`.
fn compile_splash_mali(src: &str) -> Result<(MaliDrawBinary, Vec<u8>), String> {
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
    let mut ir = output.ir.clone();
    let raw = MaliDrawBinary::compile_dialect(&output, &mut ir, &vm)?;
    let bin = MaliDrawBinary::decode(&raw)?;
    assert_eq!(bin.encode()?, raw, "MKPMAL1 re-encode is byte-identical");
    Ok((bin, raw))
}

#[test]
fn midgard_isa_tags_and_bundle_bitfields_roundtrip() {
    // 1. ALU_8 with inline 128-bit constant (r26) + FMOV (0x30) + lookahead next_tag.
    let alu = VectorAlu {
        unit: AluUnit::Vmul,
        op: AluOp::Fmov,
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
    vs.push(MirOp::StoreVaryVec4 { srcs: [Some(p[0]), Some(p[1]), Some(p[2]), Some(p[3])], vary_index: 0 });
    let vs_packed = pack_program(&vs).unwrap();
    assert_eq!(vs_packed.first_tag, BundleTag::LoadStore4);
    assert_eq!(vs_packed.work_reg_count, 1, "4 scalar lanes pack into r0");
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
    assert_eq!(fs_packed.work_reg_count, 1);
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
    assert!(bin.vertex.uniform_reg_count >= 1, "screen_size fits in Midgard push uniform r23");
    assert_eq!(bin.vertex.ubo_count, 0);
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
        .map(|v| AttributeMeta::new(1, MaliFormat::f32_lanes(v.lanes), swizzle::RGBA, v.byte_offset))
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
