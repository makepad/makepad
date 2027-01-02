// SPDX-License-Identifier: MIT OR Apache-2.0
//! WebGL and WebGPU programs from their source, through `makepad-web-gpu-core`'s pipelines, to
//! the machine code and the command stream of this HAL.
#![forbid(unsafe_code)]

use super::*;
use makepad_hal::{buffers::PipelineBlob, spirv::SpirvPipeline};
use makepad_os_agx_isa::binary::block;
use makepad_web_gpu_core::pipeline::{build_hal_render_pipeline, ShaderEntry, WgslShader};
use makepad_web_gpu_shader::{compile_webgl_program, ShaderCompileLimits, ShaderTargetDialect};
use makepad_web_types::*;

const LIMITS: ShaderCompileLimits = ShaderCompileLimits::DEFAULT;

fn glsl(webgl2: bool, vertex: &str, fragment: &str) -> ShaderEntry {
    let version = if webgl2 { "#version 300 es\n" } else { "" };
    let req = WebGlProgramCompileReq {
        vertex_source: format!("{version}{vertex}"),
        fragment_source: format!("{version}{fragment}"),
        explicit_attrib_locations: ["a0", "a1", "a2", "a3"].into_iter().zip([0, 1, 2, 3]).map(|(n, l)| (n.into(), l)).collect(),
        is_webgl2: webgl2,
    };
    ShaderEntry::WebGl(compile_webgl_program(&req, ShaderTargetDialect::SpirV, &LIMITS).unwrap())
}

fn attribute(shader_location: u32, offset: u64, format: GpuVertexFormat) -> GpuVertexAttribute {
    GpuVertexAttribute { shader_location, offset, format }
}

fn pipeline(vertex_buffers: Vec<GpuVertexBufferLayout>, is_webgl: bool) -> GpuRenderPipelineDesc {
    GpuRenderPipelineDesc {
        shader: GpuShaderId(1), fragment_shader: None, vertex_entry: "vs".into(), fragment_entry: Some("fs".into()),
        vertex_constants: Vec::new(), fragment_constants: Vec::new(), vertex_buffers,
        topology: GpuPrimitiveTopology::TriangleList, strip_index_format: None, front_face: GpuFrontFace::Ccw,
        cull_mode: GpuCullMode::None, unclipped_depth: false, depth_stencil: None,
        color_targets: vec![Some(GpuColorTargetState { format: GpuTextureFormat::Rgba8Unorm, blend: None, write_mask: GpuColorWrite::ALL })],
        sample_count: 1, sample_mask: u32::MAX, alpha_to_coverage: false, is_webgl, depth_slots: 0, label: None,
    }
}

/// The blob `gpu_core` sends for the pipeline, and the program this HAL makes of it.
fn build(shader: &ShaderEntry, desc: &GpuRenderPipelineDesc) -> (Vec<u8>, AgxDrawBinary) {
    let built = build_hal_render_pipeline(shader, None, desc, DIALECT, &LIMITS).unwrap();
    assert_eq!(built.dialect, DIALECT);
    let bin = AgxDrawBinary::decode(PipelineBlob::parse(&built.blob).unwrap().code).unwrap();
    assert_eq!((bin.geometry_words, bin.instance_words), (built.vertex_stride_words, built.instance_stride_words));
    (built.blob, bin)
}

/// A position and a texture coordinate per vertex, a transform's column and a layer per instance.
fn streams() -> Vec<GpuVertexBufferLayout> {
    use GpuVertexFormat::*;
    vec![
        GpuVertexBufferLayout { array_stride: 20, step_mode: GpuVertexStepMode::Vertex,
            attributes: vec![attribute(0, 0, Float32x3), attribute(1, 12, Float32x2)] },
        GpuVertexBufferLayout { array_stride: 20, step_mode: GpuVertexStepMode::Instance { divisor: 1 },
            attributes: vec![attribute(2, 0, Float32x4), attribute(3, 16, Float32)] },
    ]
}

#[test]
fn webgl1_programs_compile_with_their_streams_textures_and_uniforms() {
    let vertex = "
        attribute vec3 a0; attribute vec2 a1; attribute vec4 a2; attribute float a3;
        uniform mat4 u_mvp; uniform float u_weights[4];
        varying vec2 v_uv; varying float v_layer;
        void main() {
            v_uv = a1; v_layer = a3; gl_PointSize = 2.0;
            gl_Position = u_mvp * vec4(a0 * a2.w * u_weights[int(a3)] + a2.xyz, 1.0);
        }";
    let fragment = "#extension GL_OES_standard_derivatives : enable
        precision highp float;
        uniform sampler2D u_base, u_mask; uniform vec4 u_tint;
        varying vec2 v_uv; varying float v_layer;
        vec4 pick(sampler2D s, vec2 uv) { return texture2D(s, uv, -1.0); }
        void main() {
            vec4 base = pick(u_base, v_uv), mask = pick(u_mask, v_uv * 2.0);
            if (mask.a < 0.5) discard;
            float edge = length(vec2(dFdx(v_uv.x), dFdy(v_uv.y))) + fwidth(v_layer);
            gl_FragColor = mix(base, u_tint, edge) * gl_FragCoord.z;
        }";
    let (_, bin) = build(&glsl(false, vertex, fragment), &pipeline(streams(), true));
    assert_eq!((bin.geometry_words, bin.instance_words), (5, 5));
    assert!(bin.fragment.uses_discard && bin.fragment.uses_derivatives && bin.frag_coord_z.is_some());
    let slots = bin.spirv.as_ref().unwrap();
    let mut textures: Vec<_> = slots.iter().map(|s| s.texture).collect();
    textures.sort_unstable();
    assert_eq!(textures, [0, 1]);
    assert!(slots.iter().all(|s| s.sampler.is_some()));
    assert!(!bin.uniforms.is_empty() && bin.uniforms.iter().all(|u| usize::from(u.block) < block::COUNT));

    // A fragment stage that writes nothing still has a colour for the target, and the inputs a
    // vertex stage leaves out keep their words in the records.
    let (_, bin) = build(&glsl(false, "attribute vec4 a0; void main() { gl_Position = a0; }", "void main() {}"), &pipeline(streams(), true));
    assert_eq!((bin.geometry_words, bin.instance_words), (5, 5));
    assert!(bin.textures.is_empty());
}

#[test]
fn discard_and_derivatives_are_told_apart() {
    let vertex = "attribute vec4 a0; attribute vec2 a1; varying vec2 v_uv; void main() { v_uv = a1; gl_Position = a0; }";
    let uses = |body: &str| {
        let fragment = format!("#extension GL_OES_standard_derivatives : enable
            precision highp float; varying vec2 v_uv; void main() {{ {body} }}");
        let (_, bin) = build(&glsl(false, vertex, &fragment), &pipeline(streams(), true));
        (bin.fragment.uses_discard, bin.fragment.uses_derivatives)
    };
    assert_eq!(uses("gl_FragColor = vec4(v_uv, 0.0, 1.0);"), (false, false));
    assert_eq!(uses("gl_FragColor = vec4(dFdx(v_uv), dFdy(v_uv));"), (false, true));
    assert_eq!(uses("if (v_uv.x < 0.5) discard; gl_FragColor = vec4(v_uv, 0.0, 1.0);"), (true, false));
}

const BLOCKS_VERTEX: &str = "
    layout(location = 0) in vec3 a0; layout(location = 1) in vec2 a1;
    layout(location = 2) in vec4 a2; layout(location = 3) in float a3;
    layout(std140) uniform Camera { mat4 view; vec3 eye; float scale; float fov; vec3 up; } camera;
    layout(std140) uniform Bones { vec4 bone[8]; } bones;
    uniform sampler2D u_heights;
    out vec2 v_uv; flat out ivec2 v_ids;
    void main() {
        vec4 at = bones.bone[gl_InstanceID & 7] * camera.scale + textureLod(u_heights, a1, 0.0);
        v_uv = a1; v_ids = ivec2(gl_VertexID, gl_InstanceID);
        gl_Position = camera.view * vec4(a0 * a3 + a2.xyz + at.xyz - camera.eye + camera.up * camera.fov, 1.0);
    }";
const BLOCKS_FRAGMENT: &str = "precision highp float; precision highp int;
    layout(std140) uniform Light { vec3 colour; float power; } light;
    uniform sampler2D u_base;
    in vec2 v_uv; flat in ivec2 v_ids; out vec4 colour;
    void main() {
        ivec2 size = textureSize(u_base, 0);
        vec4 texel = texelFetch(u_base, ivec2(v_uv * vec2(size)), 0), sum = texture(u_base, v_uv);
        for (int i = 0; i < 4; i++) { sum += texel * float((v_ids.x >> i) & 1); }
        colour = vec4(sum.rgb * light.colour * light.power, uintBitsToFloat(floatBitsToUint(sum.a)));
    }";

#[test]
fn webgl2_programs_compile_with_uniform_blocks_and_texel_loads() {
    let shader = glsl(true, BLOCKS_VERTEX, BLOCKS_FRAGMENT);
    let (_, bin) = build(&shader, &pipeline(streams(), true));
    assert_eq!((bin.geometry_words, bin.instance_words), (5, 5));
    assert_eq!(bin.textures.len(), 2, "the heights and the base");
    assert!(bin.textures.iter().any(|t| t.size_offset.is_some()));
    let mut words: Vec<_> = bin.uniforms.iter().filter(|u| u.block >= block::UBUF0).flat_map(|u| (u.source..u.source + u.field.words).map(|w| (u.block - block::UBUF0, w))).collect();
    words.sort_unstable();
    // The words of whole blocks, their padding with them.
    let expected: Vec<_> = [(0, 28), (1, 32), (2, 4)].into_iter().flat_map(|(b, n)| (0..n).map(move |w| (b, w))).collect();
    assert_eq!(words, expected);
    // std140: `scale` shares the slot of `eye`, and `up` starts the one after `fov`.
    let ShaderEntry::WebGl(program) = shader else { unreachable!() };
    let mut camera: Vec<_> = program.reflection.uniforms.iter().filter_map(|u| u.name.strip_prefix("Camera.").map(|n| (u.byte_offset, n))).collect();
    camera.sort_unstable();
    assert_eq!(camera, [(0, "view"), (64, "eye"), (76, "scale"), (80, "fov"), (96, "up")]);
}

#[test]
fn reads_of_another_level_are_refused() {
    let build = |fragment: &str| {
        let shader = glsl(true, "layout(location = 0) in vec4 a0; void main() { gl_Position = a0; }", &format!(
            "precision highp float; precision highp int; uniform sampler2D u_base; uniform float u_lod; out vec4 colour;
            void main() {{ colour = {fragment}; }}"));
        build_hal_render_pipeline(&shader, None, &pipeline(streams(), true), DIALECT, &LIMITS)
    };
    for first in ["textureLod(u_base, gl_FragCoord.xy, 0.0)", "texelFetch(u_base, ivec2(gl_FragCoord.xy), 0)", "texture(u_base, gl_FragCoord.xy)"] {
        let built = build(first).unwrap();
        AgxDrawBinary::decode(PipelineBlob::parse(&built.blob).unwrap().code).unwrap();
    }
    for other in ["textureLod(u_base, gl_FragCoord.xy, 1.0)", "textureLod(u_base, gl_FragCoord.xy, u_lod)",
        "texelFetch(u_base, ivec2(gl_FragCoord.xy), 1)", "texelFetch(u_base, ivec2(gl_FragCoord.xy), int(u_lod))"] {
        assert!(matches!(build(other), Err(GpuError::Unsupported(_))), "{other}");
    }
}

/// The payload of a program with a uniform array of `ELEMENTS` and one texture.
const ELEMENTS: u32 = 77;

fn payload() -> SpirvPipeline {
    let fragment = "precision highp float; layout(std140) uniform Table { vec4 rows[77]; } table;
        uniform sampler2D u_base; in vec2 v_uv; out vec4 colour;
        void main() { colour = table.rows[3] * texture(u_base, v_uv); }";
    let vertex = "layout(location = 0) in vec3 a0; layout(location = 1) in vec2 a1; out vec2 v_uv;
        void main() { v_uv = a1; gl_Position = vec4(a0, 1.0); }";
    let (blob, _) = build(&glsl(true, vertex, fragment), &pipeline(streams(), true));
    SpirvPipeline::decode(PipelineBlob::parse(&blob).unwrap().code).unwrap()
}

/// A driver takes the payload from another process, so it trusts none of it.
#[test]
fn a_malformed_payload_is_an_error() {
    use makepad_web_gpu_shader::emit::emit_spirv_render_stage;
    let refused = |change: &dyn Fn(&mut SpirvPipeline), why: &str| {
        let mut p = payload();
        change(&mut p);
        let e = AgxDrawBinary::decode(&p.encode()).err().unwrap_or_else(|| panic!("compiled in spite of {why}"));
        assert!(e.contains(why), "{e:?} does not name {why:?}");
    };
    AgxDrawBinary::decode(&payload().encode()).unwrap();
    refused(&|p| p.depth_binding = 9, "depth, instance or pick");
    refused(&|p| p.instance_binding = 9, "depth, instance or pick");
    refused(&|p| p.pick_binding = 9, "depth, instance or pick");
    refused(&|p| p.pick_texture_base = 9, "depth, instance or pick");
    refused(&|p| (p.xr_vertex, p.xr_fragment) = (p.vertex.clone(), p.fragment.clone()), "multiview");
    refused(&|p| p.samplers[0].compare = true, "comparison");
    refused(&|p| p.samplers[0].pixel = true, "pixel-coordinate");
    refused(&|p| p.textures[0] = 1, "plain 2D");
    refused(&|p| p.sampler_base += 1, "sampler at binding");
    refused(&|p| { p.samplers.clear(); p.sampler_textures.clear(); }, "sampler at binding");
    refused(&|p| p.texture_base += 1, "texture at binding");
    // The array's length is a constant of the module: 4 GB of uniforms in a few hundred bytes.
    refused(&|p| {
        let mut at = 5;
        let mut patched = 0;
        while at < p.fragment.len() {
            let (op, len) = (p.fragment[at] & 0xffff, (p.fragment[at] >> 16) as usize);
            if op == 43 && p.fragment[at + 3] == ELEMENTS { p.fragment[at + 3] = 250_000_000; patched += 1; }
            at += len;
        }
        assert_eq!(patched, 1);
    }, "uniform");
    // Descriptors that the reader would give a free binding, or binding 0.
    let decorate = |p: &mut SpirvPipeline, binding: u32, change: &dyn Fn(&mut Vec<u32>, usize)| {
        let decoration = |p: &SpirvPipeline, id: Option<u32>, kind, value: Option<u32>| {
            let mut at = 5;
            while at < p.fragment.len() {
                let w = &p.fragment[at..];
                if w[0] == 4 << 16 | 71 && w[2] == kind && id.is_none_or(|id| w[1] == id) && value.is_none_or(|v| w[3] == v) { return at; }
                at += (w[0] >> 16) as usize;
            }
            panic!("no decoration {kind} of {id:?}")
        };
        let bound = decoration(p, None, BINDING, Some(binding));
        let set = decoration(p, Some(p.fragment[bound + 1]), DESCRIPTOR_SET, Some(0));
        // The later one first, so that the change of one leaves the other's place.
        for at in [bound.max(set), bound.min(set)] { change(&mut p.fragment, at); }
    };
    const BINDING: u32 = 33;
    const DESCRIPTOR_SET: u32 = 34;
    let first = payload();
    for binding in [u32::from(block::UBUF0), first.texture_base, first.sampler_base] {
        refused(&|p| decorate(p, binding, &|w, at| if w[at + 2] == DESCRIPTOR_SET { w[at + 3] = 1; }), "in set 1");
        for kind in [BINDING, DESCRIPTOR_SET] {
            refused(&|p| decorate(p, binding, &|w, at| if w[at + 2] == kind { w.drain(at..at + 4); }), "no set or binding");
        }
        let other = if binding == first.texture_base { first.sampler_base } else { first.texture_base };
        refused(&|p| decorate(p, binding, &|w, at| if w[at + 2] == BINDING { w[at + 3] = other; }), "two descriptors");
    }
    // An integer attribute as the shader declares it, not as the words of the f32 stream.
    refused(&|p| {
        let ShaderEntry::WebGl(program) = glsl(true, "layout(location = 0) in ivec4 a0; out vec2 v_uv;
            void main() { v_uv = vec2(a0.zw); gl_Position = vec4(a0); }", "precision highp float; out vec4 c; void main() { c = vec4(1.0); }")
            else { unreachable!() };
        let vertex = program.ir.functions.iter().position(|f| f.entry.as_ref()
            .is_some_and(|e| e.stage == makepad_shader::shader_ir::IrStage::Vertex)).unwrap();
        p.vertex = emit_spirv_render_stage(&program.ir, vertex as u32, &program.interface).unwrap();
    }, "f32 stream");
}

/// Four vertices, and the index buffer's four uploads: a strip with a restart in it, a strip of
/// nothing else, a triangle that needs a negative base vertex, and two meshes that share an upload.
#[test]
fn restarts_and_base_vertices_stay_inside_the_geometry() {
    let vertex = "attribute vec4 a0; void main() { gl_Position = a0; }";
    let layout = vec![GpuVertexBufferLayout { array_stride: 16, step_mode: GpuVertexStepMode::Vertex,
        attributes: vec![attribute(0, 0, GpuVertexFormat::Float32x4)] }];
    let program = |topology| build(&glsl(false, vertex, "void main() { gl_FragColor = vec4(1.0); }"),
        &GpuRenderPipelineDesc { topology, ..pipeline(layout.clone(), true) }).0;
    let mut peer = mock::Peer::new();
    let hal = Hal::new();
    register_display(&hal, &peer, Display::new(), makepad_os_hal_agx::NoAgxInput);
    let sid = hal.open(&OpenReq {backend:BACKEND_ID,dpi_hint:1.,..Default::default()}).session;
    let mut w = CmdWriter::new(sid);
    let id = |n| Id::new(n, 1);
    let (rtt, vb, narrow, wide, list, strip) = (id(0), id(0), id(1), id(2), id(0), id(1));
    w.texture_create(rtt,usage::SAMPLED|usage::RENDER_TARGET,format::RGBA8,64,32,[1,1],Default::default());
    w.buffer_create(vb,buffer_kind::VERTEX,4*16,Default::default());
    const R: u32 = u32::MAX;
    let uploads: [&[u32]; 4] = [&[0, 1, 2, R, 1, 2, 3], &[R, R, R], &[10, 11, 12], &[0, 1, 2, 10, 11, 12]];
    // Truncated to u16, the u32 marker is the u16 one.
    let bytes = |indices: &[u32], width: usize| indices.iter().flat_map(|i| i.to_le_bytes()[..width].to_vec()).collect::<Vec<u8>>();
    for (ib, width) in [(narrow, 2), (wide, 4)] {
        w.buffer_create(ib,buffer_kind::INDEX,20 * width as u64,Default::default());
        let mut at = 0;
        for upload in uploads {
            let bytes = bytes(upload, width);
            w.buffer_update(ib,at,&bytes);
            at += bytes.len() as u64;
        }
    }
    w.pipeline_create(list,DIALECT,Default::default(),&program(GpuPrimitiveTopology::TriangleList));
    w.pipeline_create(strip,DIALECT,Default::default(),&program(GpuPrimitiveTopology::TriangleStrip));
    hal.submit(&w.buf());

    let mut frame = 0;
    let mut write: Option<(u64, Vec<u32>)> = None;
    let mut draws = |write: &mut Option<(u64, Vec<u32>)>, pipeline: Id, u32s: bool, index: [u32; 2], base_vertex: i32| {
        frame += 1;
        let kicks = peer.kicks();
        w.clear();
        if let Some((at, indices)) = write.take() {
            let width = if u32s { 4 } else { 2 };
            w.buffer_update(if u32s {wide} else {narrow},at * width as u64,&bytes(&indices, width));
        }
        w.frame_begin(frame,Default::default());
        let zeros = w.put_uniform(&[0u32; 64]);
        w.pass(Pass {color: [rtt,Id::NONE,Id::NONE,Id::NONE], load:[pass_load::CLEAR;5], uniforms:zeros,..Default::default()});
        w.draw_ext(Draw {pipeline,vb,ib: if u32s {wide} else {narrow},inst:Inst::none(1),uniforms:[zeros;4],index,scissor:[0.,0.,64.,32.],
            flags: if u32s {Draw::INDEX_U32} else {0},..Default::default()},
            DrawExt { flags: draw_ext_flags::HAS_BASE_VERTEX, base_vertex, ..Default::default() });
        w.frame_end(rtt,target::TEXTURE);
        hal.submit(&w.buf());
        if peer.kicks() == kicks { return None; }
        let vdm = peer.first_vdm(kicks + 1);
        let word = |at| u32::from_le_bytes(peer.bytes(vdm + at, 4).try_into().unwrap());
        let sent = (word(104), word(116), word(124) as i32);
        peer.retire(kicks + 1);
        pumped(&hal, sid, |_| None::<()>);
        Some(sent)
    };
    for u32s in [false, true] {
        let marker = if u32s { u32::MAX } else { 0xffff };
        assert_eq!(draws(&mut write, strip, u32s, [0, 7], 0), Some((marker, 7, 0)));
        assert_eq!(draws(&mut write, list, u32s, [0, 7], 0), None, "a list has no restart marker");
        assert_eq!(draws(&mut write, strip, u32s, [0, 7], 1), None, "3 + 1 is past the geometry");
        assert_eq!(draws(&mut write, strip, u32s, [0, 7], -1), None, "0 - 1 is before it");
        for base in [0, -10, 10] { assert_eq!(draws(&mut write, strip, u32s, [7, 3], base), Some((marker, 3, base)), "a strip of restarts alone"); }
        for pipeline in [list, strip] {
            for base in [-10, -9] { assert_eq!(draws(&mut write, pipeline, u32s, [10, 3], base), Some((marker, 3, base))); }
            for base in [0, -8, -11, i32::MIN, i32::MAX] { assert_eq!(draws(&mut write, pipeline, u32s, [10, 3], base), None, "{base}"); }
            // Each mesh of the shared upload by its own indices, not by the other's.
            for base in [0, 1] { assert_eq!(draws(&mut write, pipeline, u32s, [13, 3], base), Some((marker, 3, base))); }
            for base in [-10, -9] { assert_eq!(draws(&mut write, pipeline, u32s, [16, 3], base), Some((marker, 3, base))); }
            for (first, base) in [(13, 2), (13, -1), (16, 0), (16, -8), (16, -11)] {
                assert_eq!(draws(&mut write, pipeline, u32s, [first, 3], base), None, "{first} {base}");
            }
            for (slice, base) in [([13, 6], 0), ([13, 6], -10), ([15, 2], 0)] { assert_eq!(draws(&mut write, pipeline, u32s, slice, base), None); }
            // One index of the first mesh changes, and the end of the second.
            write = Some((14, vec![9]));
            assert_eq!(draws(&mut write, pipeline, u32s, [13, 3], 0), None);
            assert_eq!(draws(&mut write, pipeline, u32s, [16, 3], -10), Some((marker, 3, -10)));
            write = Some((14, vec![1]));
            assert_eq!(draws(&mut write, pipeline, u32s, [13, 3], 0), Some((marker, 3, 0)));
            write = Some((18, vec![14]));
            assert_eq!(draws(&mut write, pipeline, u32s, [16, 3], -10), None);
            assert_eq!(draws(&mut write, pipeline, u32s, [16, 2], -10), Some((marker, 2, -10)));
            write = Some((18, vec![12]));
            assert_eq!(draws(&mut write, pipeline, u32s, [16, 3], -10), Some((marker, 3, -10)));
            // The last index was never written: 0.
            assert_eq!(draws(&mut write, pipeline, u32s, [18, 2], -10), None);
            assert_eq!(draws(&mut write, pipeline, u32s, [19, 1], 0), Some((marker, 1, 0)));
        }
    }
    hal.before_exit();
    assert_eq!(peer.live_pages(),0);
}

#[test]
fn the_canvas_kit_compiles() {
    // The kit's sources are private constants of `gpu_core`. These are the same.
    let source = include_str!("../../../../libs/web/gpu_core/src/canvas2d.rs");
    let part = |name: &str| source.split_once(&format!("const {name}: &str = \"")).unwrap().1.split_once("\";").unwrap().0;
    let module = |parts: &[&str]| ShaderEntry::Wgsl(WgslShader { source: parts.iter().map(|p| part(p)).collect() });
    let post = ["fs_half", "fs_blur", "fs_matrix", "fs_alpha", "fs_up", "fs_present"];
    for (module, entries) in [
        (module(&["VERTEX", "DRAW_HEAD", "PICK_FLOAT", "DRAW_BODY"]), &["fs_draw"][..]),
        (module(&["VERTEX", "POST_HEAD", "POST_BODY"]), &post),
        (module(&["VERTEX", "POST_HEAD", "UNDER_BODY"]), &["fs_under"]),
    ] {
        for entry in entries {
            let desc = GpuRenderPipelineDesc { fragment_entry: Some((*entry).into()), ..pipeline(Vec::new(), false) };
            let (_, bin) = build(&module, &desc);
            assert_eq!((bin.geometry_words, bin.instance_words), (0, 0), "{entry}");
        }
    }
    // Ten-bit video planes are integer textures: an error, never a draw that shows nothing.
    let deep = module(&["VERTEX", "DRAW_HEAD", "PICK_DEEP", "DRAW_BODY"]);
    let desc = GpuRenderPipelineDesc { fragment_entry: Some("fs_draw".into()), ..pipeline(Vec::new(), false) };
    let built = build_hal_render_pipeline(&deep, None, &desc, DIALECT, &LIMITS).unwrap();
    assert!(AgxDrawBinary::decode(PipelineBlob::parse(&built.blob).unwrap().code).is_err());
}

/// Six uniform blocks, so that two lie past `Draw::ubufs`, each of its own size. The texel load
/// alone reads a texture's size.
const MANY_BLOCKS: &str = "precision highp float;
    layout(std140) uniform B0 { vec4 v[1]; } b0; layout(std140) uniform B1 { vec4 v[2]; } b1;
    layout(std140) uniform B2 { vec4 v[3]; } b2; layout(std140) uniform B3 { vec4 v[4]; } b3;
    layout(std140) uniform B4 { vec4 v[5]; } b4; layout(std140) uniform B5 { vec4 v[6]; } b5;
    uniform sampler2D u_far, u_near; uniform float u_gain;
    in vec2 v_uv; out vec4 colour;
    void main() {
        colour = (b0.v[0] + b1.v[1] * b2.v[2] + b3.v[3] * b4.v[4] + b5.v[5]) * u_gain
            + texture(u_near, v_uv) * texture(u_far, v_uv.yx) + texelFetch(u_far, ivec2(1), 0);
    }";

#[test]
fn a_draw_binds_its_samplers_blocks_and_dynamic_state() {
    use apple_agx::apple9::{pack_apple9_sampler, APPLE9_SAMPLER_TABLE_STRIDE, APPLE9_TEXTURE_TABLE_STRIDE};
    use apple_agx::{AddressMode, FilterMode, SamplerDesc};
    let vertex = "layout(location = 0) in vec3 a0; layout(location = 1) in vec2 a1;
        layout(location = 2) in vec4 a2; layout(location = 3) in float a3; out vec2 v_uv;
        void main() { v_uv = a1; gl_Position = vec4(a0 * a3, 1.0) + a2; }";
    let face = GpuStencilFaceState { compare: GpuCompareFunction::Equal, ..Default::default() };
    let desc = GpuRenderPipelineDesc {
        topology: GpuPrimitiveTopology::TriangleStrip,
        depth_stencil: Some(GpuDepthStencilState { format: GpuTextureFormat::Depth24PlusStencil8, depth_write_enabled: true,
            depth_compare: GpuCompareFunction::Less, stencil_front: face, stencil_back: face, stencil_read_mask: 0xff,
            stencil_write_mask: 0xff, depth_bias: 0, depth_bias_slope_scale: 0., depth_bias_clamp: 0. }),
        ..pipeline(streams(), true)
    };
    let (blob, bin) = build(&glsl(true, vertex, MANY_BLOCKS), &desc);

    let mut peer = mock::Peer::new();
    let hal = Hal::new();
    register_display(&hal, &peer, Display::new(), makepad_os_hal_agx::NoAgxInput);
    let sid = hal.open(&OpenReq {backend:BACKEND_ID,dpi_hint:1.,..Default::default()}).session;
    let mut w = CmdWriter::new(sid);
    let id = |n| Id::new(n, 1);
    let (rtt, far, near, depth, pipe) = (id(0), id(1), id(2), id(3), id(0));
    let (vb, ib, inst) = (id(0), id(1), id(2));
    w.texture_create(rtt,usage::SAMPLED|usage::RENDER_TARGET,format::RGBA8,64,32,[1,1],Default::default());
    for (t, texel, [tw, th]) in [(far, 7, [8, 2]), (near, 9, [4, 4])] {
        w.texture_create(t,usage::SAMPLED,format::RGBA8,tw,th,[1,1],Default::default());
        w.texture_update_owned(t,0,[0,0,tw,th],0,vec![texel;64]);
    }
    w.texture_create(depth,usage::RENDER_TARGET,format::DEPTH24_STENCIL8,64,32,[1,1],Default::default());
    w.buffer_create(vb,buffer_kind::VERTEX,5*5*4,Default::default());
    w.buffer_create(ib,buffer_kind::INDEX,8,Default::default());
    w.buffer_create(inst,buffer_kind::INSTANCE,2*5*4,Default::default());
    w.buffer_update(ib,0,&[0,0,1,0,2,0,3,0]);
    // Every word names its block and its place in it.
    let words = |block: u32| std::array::from_fn::<u32, 64, _>(|i| block << 16 | i as u32);
    let bytes = |block: u32| words(block).iter().flat_map(|w| w.to_le_bytes()).collect::<Vec<u8>>();
    let ubufs: [Id; 8] = std::array::from_fn(|i| id(3 + i as u32));
    for (i, ubuf) in ubufs.iter().enumerate() {
        w.buffer_create(*ubuf,buffer_kind::UNIFORM,256,Default::default());
        w.buffer_update(*ubuf,0,&bytes(u32::from(block::UBUF0) + i as u32));
    }
    w.pipeline_create(pipe,DIALECT,Default::default(),&blob);
    hal.submit(&w.buf());

    let frame = |w: &mut CmdWriter, n: u64, change: &dyn Fn(&mut DrawExt)| {
        w.clear();
        w.frame_begin(n,Default::default());
        let pass = w.put_uniform(&words(0));
        w.pass(Pass {color: [rtt,Id::NONE,Id::NONE,Id::NONE], depth, load:[pass_load::CLEAR;5], uniforms:pass,..Default::default()});
        // In the order the program declares them.
        let tex = w.put_ids(&[far, near]);
        let uniforms = std::array::from_fn(|i| w.put_uniform(&words(1 + i as u32)));
        let samplers = w.put_items(&[
            HalSamplerDesc { address_u: 1, address_v: 2, filter_flags: 0b101, max_anisotropy: 1, ..Default::default() },
            HalSamplerDesc { address_u: 0, address_v: 1, filter_flags: 0b010, max_anisotropy: 7, ..Default::default() },
        ]);
        let ubufs_extra = w.put_ids(&ubufs[4..]);
        let mut ext = DrawExt { flags: draw_ext_flags::HAS_STENCIL_REF | draw_ext_flags::HAS_VIEWPORT | draw_ext_flags::HAS_BASE_VERTEX,
            stencil_ref: 0x5a, viewport_override: [8., 4., 32., 16.], base_vertex: 1, samplers, ubufs_extra, ..Default::default() };
        change(&mut ext);
        w.draw_ext(Draw {pipeline:pipe,vb,ib,inst:Inst::buffer(inst,0,2),index:[0,4],scissor:[0.,0.,20.,32.],tex,uniforms,
            ubufs:[ubufs[0],ubufs[1],ubufs[2],ubufs[3]],..Default::default()}, ext);
        w.frame_end(rtt,target::TEXTURE);
        hal.submit(&w.buf());
    };
    // The base vertex takes the last index past the five vertices.
    frame(&mut w, 1, &|ext| ext.base_vertex = 2);
    // A depth range the PPP record cannot hold.
    frame(&mut w, 2, &|ext| { ext.flags |= draw_ext_flags::HAS_DEPTH_RANGE; ext.depth_range = [0., 0.5]; });
    assert_eq!(peer.kicks(), 0);
    frame(&mut w, 3, &|_| {});
    assert_eq!(peer.kicks(), 1);

    let word = |va: u64| u32::from_le_bytes(peer.bytes(va, 4).try_into().unwrap());
    let vdm = peer.first_vdm(1);
    // A strip of u16 indices with primitive restart: four of them, two instances, base vertex 1.
    assert_eq!([104, 108].map(|at| word(vdm + at)), [0xffff, 0x61f0_0000 | 1 << 17 | 1 << 16 | 9 << 8]);
    assert_eq!([116, 120, 124].map(|at| word(vdm + at)), [4, 2, 1]);
    let ppp = peer.first_ppp(1);
    assert_eq!([0x78, 0x80].map(|at| word(ppp + at) & 0xff), [0x5a; 2]);
    assert_eq!(std::array::from_fn(|i| f32::from_bits(word(ppp + 0xd0 + 4 * i as u64))), [24f32, 16., 12., -8., 0., 1.]);
    let scissor = peer.fragment_quad(1, 0x7b0);
    assert_eq!([word(scissor), word(scissor + 4)], [8 << 16 | 20, 4 << 16 | 20]);

    let [textures, samplers, _, _, uniforms] = peer.first_roots(1);
    let sampler = |wrap_s, wrap_t, mag_filter, min_filter, max_anisotropy| pack_apple9_sampler(&SamplerDesc { mag_filter, min_filter,
        wrap_s, wrap_t, max_anisotropy, ..Default::default() }).unwrap();
    let expected = [sampler(AddressMode::Repeat, AddressMode::MirrorRepeat, FilterMode::Linear, FilterMode::Nearest, 1),
        sampler(AddressMode::ClampToEdge, AddressMode::Repeat, FilterMode::Nearest, FilterMode::Linear, 4)];
    let slots = bin.spirv.as_ref().unwrap();
    assert_eq!(slots.len(), 2);
    // Each texture sits beside its own sampler, whichever slots the program has them in.
    let mut pairs: Vec<_> = (0..2).map(|at| {
        let texels = peer.texture(textures + (at * APPLE9_TEXTURE_TABLE_STRIDE) as u64);
        (peer.bytes(texels, 1)[0], peer.bytes(samplers + (at * APPLE9_SAMPLER_TABLE_STRIDE) as u64, APPLE9_SAMPLER_TABLE_STRIDE))
    }).collect();
    pairs.sort_unstable();
    assert_eq!(pairs, [(7, expected[0].to_vec()), (9, expected[1].to_vec())]);
    // The bank has all of block i's i + 1 vectors, the draw call's (the plain uniforms, and what the
    // position needs) and the size of the first declared texture. The words of the texture handles
    // stay zero. Both stages have a copy of what both read.
    let bank: Vec<_> = (0..bin.uniform_words).map(|i| word(uniforms + 4 * u64::from(i))).collect();
    // Word by word: the vertex stage's draw call, then what the fragment stage reads.
    let run = |block: u16, vectors: u32| (0..4 * vectors).map(move |i| u32::from(block) << 16 | i);
    let mut expected: Vec<u32> = run(block::DRAW_CALL, 5).chain(run(block::DRAW_CALL, 5)).collect();
    expected.extend((0..6).flat_map(|b| run(block::UBUF0 + b, u32::from(b) + 1)));
    expected.extend([0, 0, 8f32.to_bits(), 2f32.to_bits()]);
    assert_eq!(bank, expected);
    // The program reads each word where its own table says that word is, and each once.
    let mut placed = vec![0; bank.len()];
    for u in &bin.uniforms {
        for i in 0..u.field.words {
            placed[(u.field.offset + i) as usize] += 1;
            assert_eq!(bank[(u.field.offset + i) as usize], u32::from(u.block) << 16 | (u.source + i));
        }
    }
    assert!(placed[..bank.len() - 4].iter().all(|n| *n == 1) && placed[bank.len() - 4..] == [0; 4]);
    assert_eq!(bin.textures.iter().map(|t| t.size_offset).collect::<Vec<_>>(), [Some(bin.uniform_words - 2), None]);

    // The target reads back once the pass that drew it retires.
    peer.retire(1);
    w.clear();
    w.texture_readback(rtt, 5, [0, 0, 64, 32]);
    hal.submit(&w.buf());
    let read = pumped(&hal, sid, |ev| match ev { HalEvent::Readback { req, status, rect, .. } => Some((req, status, rect)), _ => None });
    assert_eq!(read, [(5, readback::OK, [0, 0, 64, 32])]);
    hal.before_exit();
    assert_eq!(peer.live_pages(),0);
}
