#![forbid(unsafe_code)]

use makepad_os_agx_isa::{AgxArch, AgxDrawBinary, Blend, BlendFactor, BlendOp, ColorTarget, DrawOptions, TileFormat};
use makepad_os_agx_isa::binary::{Interpolation, MAGIC};
use makepad_script::shader_backend::ShaderBackend;
use makepad_script::shader_ir_draw::{compile_draw_shader_ir_with, IrCompileOptions};
use makepad_script::{ScriptMod, ScriptVm, ScriptVmBase, ScriptVmHost};
fn with_splash_ir<T>(
    src: &str,
    compile: impl FnOnce(&makepad_shader::shader_output::ShaderOutput, &ScriptVm) -> Result<T, String>,
) -> Result<T, String> {
    let mut host = ScriptVmHost::new(0i32, ());
    let mut vm = ScriptVm { host: host.host_context(), bx: Box::new(ScriptVmBase::new()) };
    vm.capture_errors();
    let code = format!("use mod.pod.*\nuse mod.math.*\nuse mod.shader\n{src}");
    let value = vm.eval(ScriptMod::new("", "", "agx_draw.splash", 0, 0, &code, &[]));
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

const PANEL: &str = r#"{
    geom: shader.vertex_buffer(vec2f, nil)
    vertex_pos: shader.vertex_position(vec4f)
    fb0: shader.fragment_output(0, vec4f)
    tint: shader.instance(vec4f)
    radius: shader.uniform(f32)
    uv: shader.varying(vec2f)
    vertex: fn() {
        self.uv = self.geom
        self.vertex_pos = vec4f(self.geom, 0.0, 1.0)
    }
    fragment: fn() {
        let q = abs(self.uv * 2.0 - vec2f(1.0)) - vec2f(0.8 - self.radius)
        let d = length(max(q, vec2f(0.0))) + min(max(q.x, q.y), 0.0) - self.radius
        let fill = 1.0 - smoothstep(-0.02, 0.0, d)
        let border = 1.0 - smoothstep(0.0, 0.03, abs(d))
        let shadow = exp(-8.0 * max(0.0, d))
        var color = self.tint
        if d > 0.0 {
            color = vec4f(0.0, 0.0, 0.0, shadow * 0.5)
        } else {
            color = mix(self.tint, vec4f(1.0), border) * fill
        }
        self.fb0 = color
    }
}"#;

const TEXTURE: &str = r#"{
    geom: shader.vertex_buffer(vec2f, nil)
    vertex_pos: shader.vertex_position(vec4f)
    fb0: shader.fragment_output(0, vec4f)
    image: shader.texture_2d(float)
    uv: shader.varying(vec2f)
    vertex: fn() {
        self.uv = self.geom
        self.vertex_pos = vec4f(self.geom, 0.0, 1.0)
    }
    fragment: fn() { self.fb0 = self.image.sample(self.uv) }
}"#;

fn compile(src: &str, blend: Option<Blend>) -> AgxDrawBinary {
    with_splash_ir(src, |output, vm| {
        let bin = AgxDrawBinary::compile(output, &output.ir, vm, DrawOptions { blend, ..Default::default() })?;
        let raw = bin.encode()?;
        assert_eq!(raw[..8], MAGIC);
        assert_eq!(AgxDrawBinary::decode(&raw)?, bin);
        Ok(bin)
    }).unwrap()
}

#[test]
fn quad_mat4_transforms_and_uniform_blocks() {
    let bin = compile(DRAW_QUAD, None);
    for block in 0..3 { assert!(bin.uniforms.iter().any(|u| u.block == block)); }
    assert!(bin.uniforms.iter().any(|u| u.field.words >= 16));
    assert_eq!(bin.usc_pointers().map(|u| u.first_half).collect::<Vec<_>>(), [0, 4, 8]);
}

#[test]
fn draw_color_premultiplied_instance() {
    let bin = compile(DRAW_COLOR, Some(Blend::PREMULTIPLIED));
    assert_eq!(bin.geometry_words, 2);
    assert!(bin.instances.iter().any(|f| f.words == 4));
    assert!(bin.coefficients.iter().any(|c| c.interpolation == Interpolation::Flat));
    let mut raw = bin.encode().unwrap();
    let last = raw.len() - 1;
    raw[last] ^= 0x80;
    assert!(AgxDrawBinary::decode(&raw).is_err());
    assert!(AgxDrawBinary::decode(&raw[..64]).is_err());
    let mut damaged = bin;
    damaged.vertex.code[0] = 0xff;
    assert!(damaged.encode().is_err());
}

#[test]
fn text_atlas_derivatives_and_discard() {
    let bin = compile(DRAW_TEXT, Some(Blend::PREMULTIPLIED));
    assert_eq!(bin.textures.len(), 1);
    assert!(bin.textures[0].size_offset.is_some());
    assert!(bin.fragment.uses_discard);
}

#[test]
fn sdf_border_shadow_and_conditional_straight_alpha() {
    let a = compile(PANEL, Some(Blend::STRAIGHT));
    let b = compile(PANEL, Some(Blend::PREMULTIPLIED));
    let c = compile(PANEL, None);
    assert_eq!(a.vertex, b.vertex);
    assert_ne!(a.fragment, b.fragment);
    assert_ne!(b.fragment, c.fragment);
}

#[test]
fn textured_quad_links_perspective_and_sampler() {
    let bin = compile(TEXTURE, None);
    assert_eq!(bin.textures.len(), 1);
    assert_eq!(bin.textures[0].slot, 0);
    assert_eq!(bin.coefficients[0].coefficient, 0);
    let uv = bin.coefficients.iter().find(|c| c.interpolation == Interpolation::Perspective).unwrap();
    assert_eq!((uv.uv_slot, uv.coefficient, uv.count), (4, 1, 2));
    assert_eq!(bin.frag_coord_z, None);

    // FragCoord.z iterates the CF slot after the packed varyings.
    let depth = TEXTURE
        .replace("    uv: shader.varying(vec2f)", "    uv: shader.varying(vec2f)\n    frag_coord: shader.fragment_position(vec4f)")
        .replace("self.image.sample(self.uv) }", "self.image.sample(self.uv) * self.frag_coord.z }");
    let z = compile(&depth, None);
    assert_eq!(z.frag_coord_z, Some(3));
    let iter = |r| apple_agx::apple9::isa::encode_iter_linear(r, 3).unwrap();
    assert!((0..96).any(|r| z.fragment.code.windows(iter(r).len()).any(|w| w == iter(r))));
}

#[test]
fn video_texture_samples_like_a_level_zero_2d_read() {
    let video = TEXTURE
        .replace("image: shader.texture_2d(float)", "image: shader.texture_video()")
        .replace("self.image.sample(self.uv)", "self.image.sample_video(self.uv)");
    let lod0 = TEXTURE.replace("self.image.sample(self.uv)", "self.image.sample_lod(self.uv, 0.0)");
    let (video, lod0) = (compile(&video, None), compile(&lod0, None));
    assert_eq!(video.textures.len(), 1);
    assert!(!video.fragment.uses_derivatives);
    assert_eq!(video.fragment, lod0.fragment);
    assert_eq!(video.textures, lod0.textures);
}

#[test]
fn cache_memoizes_binaries_and_separates_blend_modes() {
    use makepad_os_agx_isa::{binary::{COMPILER_ABI_VERSION, G16G}, shader_cache::{compute_shader_cache_key, AgxShaderCache}};
    with_splash_ir(DRAW_COLOR, |output, vm| {
        let cache = AgxShaderCache::in_memory(COMPILER_ABI_VERSION, G16G.into());
        let straight_options = DrawOptions { blend: Some(Blend::STRAIGHT), ..Default::default() };
        let raw = cache.compile_or_lookup(output, &output.ir, vm)?;
        let straight = cache.compile_with_options(output, &output.ir, vm, straight_options)?;
        assert_ne!(raw, straight);
        assert_eq!(cache.compile_or_lookup(output, &output.ir, vm)?, raw);
        assert_eq!(cache.compile_with_options(output, &output.ir, vm, straight_options)?, straight);
        let key = |abi, gpu, options| compute_shader_cache_key(abi, gpu, options, output, &output.ir, vm);
        let base = key(COMPILER_ABI_VERSION, G16G.into(), DrawOptions::default());
        assert_ne!(base, key(COMPILER_ABI_VERSION, G16G.into(), straight_options));
        let min = Some(Blend::uniform(BlendFactor::One, BlendFactor::One, BlendOp::Min));
        assert_ne!(key(COMPILER_ABI_VERSION, G16G.into(), DrawOptions { blend: min, ..Default::default() }),
            key(COMPILER_ABI_VERSION, G16G.into(), DrawOptions { blend: Some(Blend::MAX), ..Default::default() }));
        assert_ne!(base, key(COMPILER_ABI_VERSION.wrapping_add(1), G16G.into(), DrawOptions::default()));
        assert_ne!(base, key(COMPILER_ABI_VERSION, u32::from(G16G).wrapping_add(1), DrawOptions::default()));
        Ok(())
    }).unwrap();
}

#[test]
fn general_blends_and_wide_targets_round_trip_and_relink() {
    let blend = Some(Blend::uniform(BlendFactor::SrcAlphaSaturated, BlendFactor::OneMinusDst, BlendOp::ReverseSubtract));
    with_splash_ir(DRAW_COLOR, |output, vm| {
        for format in TileFormat::ALL {
            let options = DrawOptions { blend, format, arch: AgxArch::Apple9 };
            let bin = AgxDrawBinary::compile(output, &output.ir, vm, options)?;
            assert_eq!(AgxDrawBinary::decode(&bin.encode()?)?, bin, "{format:?}");
            assert_eq!(bin.fragment.exports.len(), 1);
            assert!(AgxDrawBinary::compile(output, &output.ir, vm, DrawOptions { arch: AgxArch::Agx2, ..options }).is_err());
        }
        // A variant of the dialect binary keeps the body and exports what a direct compile does.
        let dialect = AgxDrawBinary::compile(output, &output.ir, vm, DrawOptions::default())?;
        assert_eq!(dialect.fragment_variant(&[DrawOptions::default().target()])?, None);
        for target in [
            ColorTarget { format: TileFormat::Unorm8, blend: None, write_mask: 0xf },
            ColorTarget { format: TileFormat::F16x4, blend: Some(Blend::PREMULTIPLIED), write_mask: 0xf },
            ColorTarget { format: TileFormat::R8, blend: Some(Blend::ADD), write_mask: 0xf },
        ] {
            let direct = AgxDrawBinary::compile(output, &output.ir, vm,
                DrawOptions { blend: target.blend, format: target.format, arch: AgxArch::Apple9 })?;
            let code = dialect.fragment_variant(&[target])?.ok_or("variant expected")?;
            apple_agx::apple9::isa::validate_apple9_stage(&code)?;
            let (old, new) = (dialect.fragment.exports[0], direct.fragment.exports[0]);
            assert_eq!(old.at, new.at, "{target:?}");
            let export = &direct.fragment.code[new.at as usize..new.end as usize];
            assert_eq!(code[..old.at as usize], dialect.fragment.code[..old.at as usize]);
            assert!(code.windows(export.len()).any(|w| w == export), "{target:?}");
        }
        Ok(())
    }).unwrap();
}

#[test]
fn mat2_mat3_uniform_columns_skip_host_padding() {
    let source = r#"{
        geom: shader.vertex_buffer(vec2f, nil)
        vertex_pos: shader.vertex_position(vec4f)
        fb0: shader.fragment_output(0, vec4f)
        a: shader.uniform(mat2x2f)
        b: shader.uniform(mat3x3f)
        vertex: fn() {
            let p = self.a * self.geom
            self.vertex_pos = vec4f(self.b * vec3f(p, 1.0), 1.0)
        }
        fragment: fn() { self.fb0 = vec4f(1.0) }
    }"#;
    let bin = compile(source, None);
    let host: Vec<u32> = (0..16).collect();
    let mut dst = vec![u32::MAX; bin.uniform_words as usize];
    assert!(bin.pack_uniforms(&[], &[], &mut dst).is_err());
    assert!(dst.iter().all(|v| *v == u32::MAX));
    bin.pack_uniforms(&[&[], &[], &[], &host], &[], &mut dst).unwrap();
    // mat2 occupies four words. Each of the mat3's three columns occupies four host slots.
    assert_eq!(&dst[..13], &[0,1,2,3,4,5,6,8,9,10,12,13,14]);
}

const MATH: &str = r#"{
    geom: shader.vertex_buffer(vec2f, nil)
    vertex_pos: shader.vertex_position(vec4f)
    fb0: shader.fragment_output(0, vec4f)
    uv: shader.varying(vec2f)
    vertex: fn() {
        self.uv = self.geom
        self.vertex_pos = vec4f(self.geom, 0.0, 1.0)
    }
    fragment: fn() {
        let v = normalize(self.uv + vec2f(0.125, 0.25))
        let x = dot(self.uv, v)
        let h = f16(x)
        let a = atan(v.y) + cos(x) * sin(v.x)
        let b = pow(1.0 + abs(x), 2.0) + log(1.0 + abs(v.x))
        let c = step(0.5, fract(x)) + ceil(x) - floor(x)
        self.fb0 = vec4f(a, b, c, f32(h))
    }
}"#;

#[test]
fn vector_math_and_half_rounding_compile() {
    let bin = compile(MATH, None);
    assert!(!bin.fragment.uses_discard);
    assert!(bin.textures.is_empty());
}

// Thirteen independent taps around one coordinate, the shape of a Gauss pyramid downsample.
const BLUR: &str = r#"{
    geom: shader.vertex_buffer(vec2f, nil)
    vertex_pos: shader.vertex_position(vec4f)
    fb0: shader.fragment_output(0, vec4f)
    image: shader.texture_2d(float)
    texel: shader.uniform(vec2f)
    uv: shader.varying(vec2f)
    vertex: fn() {
        self.uv = self.geom
        self.vertex_pos = vec4f(self.geom, 0.0, 1.0)
    }
    fragment: fn() {
        let p = self.uv
        let t = self.texel
        var c = self.image.sample(p) * 0.125
        c = c + self.image.sample(p + t * vec2f(-1.0, -1.0)) * 0.125
        c = c + self.image.sample(p + t * vec2f(1.0, -1.0)) * 0.125
        c = c + self.image.sample(p + t * vec2f(-1.0, 1.0)) * 0.125
        c = c + self.image.sample(p + t * vec2f(1.0, 1.0)) * 0.125
        c = c + self.image.sample(p + t * vec2f(-2.0, -2.0)) * 0.03125
        c = c + self.image.sample(p + t * vec2f(0.0, -2.0)) * 0.0625
        c = c + self.image.sample(p + t * vec2f(2.0, -2.0)) * 0.03125
        c = c + self.image.sample(p + t * vec2f(-2.0, 0.0)) * 0.0625
        c = c + self.image.sample(p + t * vec2f(2.0, 0.0)) * 0.0625
        c = c + self.image.sample(p + t * vec2f(-2.0, 2.0)) * 0.03125
        c = c + self.image.sample(p + t * vec2f(0.0, 2.0)) * 0.0625
        c = c + self.image.sample(p + t * vec2f(2.0, 2.0)) * 0.03125
        self.fb0 = c
    }
}"#;

// Half-typed colour math: every f16 result keeps its own rounding point.
const HALF: &str = r#"{
    geom: shader.vertex_buffer(vec2f, nil)
    vertex_pos: shader.vertex_position(vec4f)
    fb0: shader.fragment_output(0, vec4f)
    uv: shader.varying(vec2f)
    vertex: fn() {
        self.uv = self.geom
        self.vertex_pos = vec4f(self.geom, 0.0, 1.0)
    }
    fragment: fn() {
        let a = f16(self.uv.x)
        let b = f16(self.uv.y)
        let c = a * b + a
        let d = max(-c, abs(b))
        self.fb0 = vec4f(f32(c), f32(d), f32(d * a), 1.0)
    }
}"#;

const SWAP: &str = r#"{
    geom: shader.vertex_buffer(vec2f, nil)
    vertex_pos: shader.vertex_position(vec4f)
    fb0: shader.fragment_output(0, vec4f)
    uv: shader.varying(vec2f)
    vertex: fn() {
        self.uv = self.geom
        self.vertex_pos = vec4f(self.geom, 0.0, 1.0)
    }
    fragment: fn() {
        var p = self.uv
        p.xy = p.yx
        self.fb0 = vec4f(p, 0.0, 1.0)
    }
}"#;

#[test]
fn overlapping_swizzle_reads_both_original_lanes() {
    // The explicit temporary is the scalar lowering of the same simultaneous assignment.
    let with_temp = SWAP.replace("p.xy = p.yx", "let old = p.yx\n        p.xy = old");
    let a = compile(SWAP, None);
    let b = compile(&with_temp, None);
    assert_eq!(a.fragment, b.fragment);
}

#[test]
fn image_and_render_target_samples_preserve_ir_coordinates() {
    use makepad_shader::{makepad_live_id::LiveId, shader_ir::ExprKind};
    with_splash_ir(TEXTURE, |output, vm| {
        let options = DrawOptions { blend: None, ..Default::default() };
        let expected = AgxDrawBinary::compile(output, &output.ir, vm, options)?;
        for method in ["sample2d", "sample2d_rt"] {
            let mut ir = output.ir.clone();
            let mut samples = 0;
            for e in ir.functions.iter_mut().flat_map(|f| &mut f.exprs) {
                if let ExprKind::Sample(s) = &mut e.kind {
                    s.method = LiveId::from_str(method);
                    samples += 1;
                }
            }
            assert!(samples > 0);
            assert_eq!(AgxDrawBinary::compile(output, &ir, vm, options)?, expected);
        }
        Ok(())
    }).unwrap();
}

#[test]
fn agx2_and_apple9_both_compile_all_conformance_shaders() {
    for (name, src, blend, format) in [
        ("DRAW_QUAD", DRAW_QUAD, None, TileFormat::Unorm8),
        ("DRAW_COLOR", DRAW_COLOR, Some(Blend::PREMULTIPLIED), TileFormat::Unorm8),
        ("DRAW_TEXT", DRAW_TEXT, Some(Blend::PREMULTIPLIED), TileFormat::Unorm8),
        ("PANEL", PANEL, Some(Blend::STRAIGHT), TileFormat::Rgb10A2),
        ("TEXTURE", TEXTURE, None, TileFormat::Unorm8),
        ("MATH", MATH, None, TileFormat::Unorm8),
        ("SWAP", SWAP, None, TileFormat::Unorm8),
        ("BLUR", BLUR, None, TileFormat::Unorm8),
        ("HALF", HALF, None, TileFormat::Unorm8),
    ] {
        with_splash_ir(src, |output, vm| {
            let a9 = AgxDrawBinary::compile(
                output,
                &output.ir,
                vm,
                DrawOptions { blend, format, arch: AgxArch::Apple9 },
            )?;
            let a2 = AgxDrawBinary::compile(
                output,
                &output.ir,
                vm,
                DrawOptions { blend, format, arch: AgxArch::Agx2 },
            )?;
            let stats = apple_agx::apple9::isa::apple9_stage_stats(&a9.fragment.code).unwrap();
            match name {
                // The uniform and sample mask, then per four samples their coordinates and per
                // eight their results, not a pair of waits per tap.
                "BLUR" => assert!(stats.texture_samples == 13 && stats.waits <= 9, "{name}: {stats:?}"),
                "HALF" => assert!(stats.instructions <= 40, "{name}: {stats:?}"),
                _ => {}
            }
            assert_eq!(a9.options.arch, AgxArch::Apple9, "{name}");
            assert_eq!(a2.options.arch, AgxArch::Agx2, "{name}");
            assert_eq!(a2.vertex.publication_count, 0, "{name}");
            assert_eq!(
                a9.vertex.publication_count,
                a9.vertex_output_words(),
                "{name}: Apple9 VS must assign disjoint cr(uvs_slot) per UVS export"
            );
            assert_ne!(a9.vertex.code, a2.vertex.code, "{name}: Apple9 and AGX2 ISA differ");
            // Apple9 user varyings must be packed gaplessly from UVS 4 in exact PPP+4 group order
            // (Perspective -> Flat -> Linear) so `4 + smooth + flat + linear == vertex_output_words()`.
            let mut next_uv = 4u8;
            let mut last_group = 0u8;
            for c in &a9.coefficients {
                if c.coefficient == 0 {
                    continue;
                }
                let group = match c.interpolation {
                    Interpolation::Perspective => 0u8,
                    Interpolation::Flat => 1u8,
                    Interpolation::Linear => 2u8,
                };
                assert!(group >= last_group, "{name}: Apple9 CF groups out of order: {:?}", a9.coefficients);
                assert_eq!(c.uv_slot, next_uv, "{name}: gap in Apple9 UVS slots: {:?}", a9.coefficients);
                assert_eq!(c.coefficient, next_uv - 3, "{name}: CF slot mismatch: {:?}", a9.coefficients);
                next_uv += c.count;
                last_group = group;
            }
            assert_eq!(u16::from(next_uv), a9.vertex_output_words(), "{name}: scalar_outputs mismatch");
            assert_eq!(AgxDrawBinary::decode(&a9.encode()?)?, a9, "{name} Apple9 roundtrip");
            assert_eq!(AgxDrawBinary::decode(&a2.encode()?)?, a2, "{name} AGX2 roundtrip");
            Ok(())
        }).unwrap();
    }
    // Enforce byte-for-byte parity between live `ShaderIR -> Apple9 ISA` compilation and the
    // `no_std` embedded binaries executed by M4 bare-metal Gate G4-HAL and the live GPU WM.
    let mut mismatches = Vec::new();
    for (embedded, src, blend) in [
        (&apple_agx::PANEL_STRAIGHT, PANEL, Some(Blend::STRAIGHT)),
        (&apple_agx::DRAW_COLOR_PREMUL, DRAW_COLOR, Some(Blend::PREMULTIPLIED)),
        (&apple_agx::TEXTURE_REPLACE, TEXTURE, None),
    ] {
        let compiled = with_splash_ir(src, |output, vm| {
            AgxDrawBinary::compile(
                output,
                &output.ir,
                vm,
                DrawOptions { blend, format: TileFormat::Unorm8, arch: AgxArch::Apple9 },
            )
        })
        .unwrap();
        fn trim_halt(code: &[u8]) -> &[u8] {
            let end = code
                .windows(4)
                .rposition(|w| w == [0x0e, 0x00, 0x00, 0x00])
                .map(|i| i + 4)
                .unwrap_or(code.len());
            &code[..end]
        }
        let fmt_hex = |bs: &[u8]| -> String {
            bs.chunks(16)
                .map(|c| c.iter().map(|b| format!("{b:#04x}")).collect::<Vec<_>>().join(","))
                .collect::<Vec<_>>()
                .join(",\n        ")
        };
        if compiled.vertex.code != embedded.vs_padded() {
            mismatches.push(format!(
                "{} VS (pub={}):\n        {},",
                embedded.name,
                compiled.vertex.publication_count,
                fmt_hex(trim_halt(&compiled.vertex.code)),
            ));
        }
        if compiled.fragment.code != embedded.fs_padded() {
            mismatches.push(format!(
                "{} FS (pub={}):\n        {},",
                embedded.name,
                compiled.fragment.publication_count,
                fmt_hex(trim_halt(&compiled.fragment.code)),
            ));
        }
        assert_eq!(compiled.fragment.uses_discard, embedded.uses_discard, "{} discard", embedded.name);
        if mismatches.is_empty() {
            assert_eq!(compiled.vertex.publication_count, embedded.vs_publication_count, "{} VS pub", embedded.name);
            assert_eq!(compiled.fragment.publication_count, embedded.fs_publication_count, "{} FS pub", embedded.name);
        }
    }
    assert!(mismatches.is_empty(), "embedded Apple9 shaders out of sync:\n{}", mismatches.join("\n"));
}
