#![forbid(unsafe_code)]

//! Resource binding tests for `makepad-web-gpu-core`, each run headless (what a pass bound,
//! read back through the pass probe) and, on a Metal device, live (the pixels or buffer the
//! GPU wrote):
//! - `wgsl_render_pipeline_with_separate_fragment_module_and_uniform_texture_bindings`
//! - `wgsl_compute_pipeline_reflects_storage_and_uniform_bindings`
//! - `wgsl_compute_dispatch_reads_a_previous_dispatch_write_through_another_view`
//! - `webgl2_bind_buffer_range_honors_nonzero_ubo_offset`
//! - `msaa_load_resolves_into_another_target_and_discard_drops_the_image`

use makepad_hal::types::{dialect as hal_dialect, Id as HalId};
use makepad_shader::shader_ir_compute::{ComputeSlotKind, ComputeTarget};
use makepad_web_gpu_core::pipeline::hal_dialect_to_shader_target;
use makepad_web_gpu_core::{HalGpuBackend, HalGpuDevice};
use makepad_web_gpu_shader::{
    compile_wgsl_compute_program, emit::kernel_layout, ShaderCompileLimits, ShaderTargetDialect, WgslStageSource,
};
use makepad_web_types::{
    CanvasSurfaceDesc, GpuBufferDesc, GpuBufferId, GpuBufferUsage, GpuColorAttachment,
    GpuColorTargetState, GpuCommand, GpuComputePassCmd, GpuComputePipelineDesc, GpuCullMode,
    GpuDevice, GpuError, GpuFrontFace, GpuLoadOp, GpuPrimitiveTopology, GpuRenderPassCmd,
    GpuRenderPipelineDesc, GpuRenderPipelineId, GpuRenderTarget, GpuResourceBinding,
    GpuSamplerDesc, GpuShaderId, GpuStoreOp, GpuSurfaceId, GpuTexDataLayout, GpuTextureAspect,
    GpuTextureDesc, GpuTextureFormat, GpuTextureId, GpuTextureUsage, GpuTextureViewDimension,
    GpuTextureWriteDst, ReadbackTarget, WebGlProgramCompileReq, Web3dApi,
};

fn f32_bytes(vals: &[f32]) -> Vec<u8> {
    vals.iter().flat_map(|v| v.to_le_bytes()).collect()
}

fn bytes_to_f32s(bytes: &[u8]) -> Vec<f32> {
    bytes.chunks_exact(4).map(|c| f32::from_le_bytes([c[0], c[1], c[2], c[3]])).collect()
}

fn words(bytes: &[u8]) -> Vec<u32> {
    bytes.chunks_exact(4).map(|c| u32::from_le_bytes([c[0], c[1], c[2], c[3]])).collect()
}

fn validation_message(r: Result<(), GpuError>, what: &str) -> String {
    match r {
        Err(GpuError::Validation(msg)) => msg,
        other => panic!("{what}: expected a validation error, got {other:?}"),
    }
}

/// A `len`-byte buffer whose bytes at `offset` are `data` and whose other bytes are 0xEE, so a
/// binding that ignores its offset reads garbage.
fn buffer_with(dev: &mut HalGpuDevice, len: u64, usage: GpuBufferUsage, offset: u64, data: &[u8]) -> GpuBufferId {
    let id = dev.create_buffer(GpuBufferDesc { size: len, usage: usage.union(GpuBufferUsage::COPY_DST), label: None })
        .expect("create buffer");
    dev.write_buffer(id, 0, &vec![0xEE; len as usize]).expect("fill buffer");
    dev.write_buffer(id, offset, data).expect("write buffer");
    id
}

fn canvas(dev: &mut HalGpuDevice) -> GpuSurfaceId {
    dev.create_canvas_surface(CanvasSurfaceDesc {
        width: 32,
        height: 32,
        format: GpuTextureFormat::Bgra8Unorm,
        preserve_drawing_buffer: true,
        ..CanvasSurfaceDesc::default()
    })
    .expect("create canvas")
}

fn pipeline_desc(shader: GpuShaderId, fragment: Option<GpuShaderId>, is_webgl: bool) -> GpuRenderPipelineDesc {
    GpuRenderPipelineDesc {
        shader,
        fragment_shader: fragment,
        vertex_entry: if is_webgl { "main".into() } else { "vs".into() },
        fragment_entry: Some(if is_webgl { "main".into() } else { "fs".into() }),
        vertex_constants: Vec::new(),
        fragment_constants: Vec::new(),
        vertex_buffers: Vec::new(),
        topology: GpuPrimitiveTopology::TriangleList,
        strip_index_format: None,
        front_face: GpuFrontFace::Ccw,
        cull_mode: GpuCullMode::None,
        unclipped_depth: false,
        depth_stencil: None,
        color_targets: vec![GpuColorTargetState { format: GpuTextureFormat::Bgra8Unorm, ..GpuColorTargetState::default() }],
        sample_count: 1,
        sample_mask: u32::MAX,
        alpha_to_coverage: false,
        is_webgl,
        label: None,
    }
}

fn draw_pass(dev: &mut HalGpuDevice, surf: GpuSurfaceId, mut commands: Vec<GpuRenderPassCmd>) -> Result<(), GpuError> {
    commands.push(GpuRenderPassCmd::Draw { vertex_count: 3, instance_count: 1, first_vertex: 0, first_instance: 0 });
    dev.submit(&[GpuCommand::RenderPass {
        label: None,
        color_attachments: vec![GpuColorAttachment {
            target: GpuRenderTarget::Canvas(surf),
            resolve_target: None,
            load_op: GpuLoadOp::Clear([0.0, 0.0, 1.0, 1.0]),
            store_op: GpuStoreOp::Store,
        }],
        depth_stencil_attachment: None,
        commands,
    }])
}

fn center_pixel(dev: &mut HalGpuDevice, surf: GpuSurfaceId) -> Vec<u8> {
    dev.readback_texture(ReadbackTarget::Canvas(surf), [16, 16, 1, 1]).expect("readback center pixel")
}

fn assert_pixel_near(px: &[u8], want: [u8; 4], what: &str) {
    let close = px.len() == 4 && px.iter().zip(want).all(|(a, b)| a.abs_diff(b) <= 2);
    assert!(close, "{what}: center pixel {px:?}, expected about {want:?}");
}

// --- WGSL render: separate vertex and fragment modules ---

const WGSL_VERTEX: &str = r#"
struct Xf { scale_offset: vec4<f32> };
@group(0) @binding(0) var<uniform> xf: Xf;
struct VOut { @builtin(position) pos: vec4<f32>, @location(0) uv: vec2<f32> };
@vertex fn vs(@builtin(vertex_index) vi: u32) -> VOut {
    let p = vec2<f32>(f32(i32(vi & 1u) * 4 - 1), f32(i32(vi >> 1u) * 4 - 1));
    var o: VOut;
    o.pos = vec4<f32>(p * xf.scale_offset.x + xf.scale_offset.zw, 0.0, 1.0);
    o.uv = vec2<f32>(0.5, 0.5);
    return o;
}
"#;

const WGSL_FRAGMENT: &str = r#"
struct Tint { color: vec4<f32> };
@group(0) @binding(1) var<uniform> tint: Tint;
@group(1) @binding(0) var tex: texture_2d<f32>;
@group(1) @binding(1) var samp: sampler;
@fragment fn fs(@location(0) uv: vec2<f32>) -> @location(0) vec4<f32> {
    return textureSample(tex, samp, uv) * tint.color;
}
"#;

struct WgslDraw {
    pipe: GpuRenderPipelineId,
    xf: GpuBufferId,
    tint: GpuBufferId,
    tex: GpuTextureId,
}

const XF: [f32; 4] = [1.0, 0.0, 0.0, 0.0];
const TINT: [f32; 4] = [1.0, 0.5, 1.0, 1.0];
const TEXEL: [u8; 4] = [200, 100, 50, 255];

fn wgsl_draw_setup(dev: &mut HalGpuDevice) -> WgslDraw {
    let (vs, _) = dev.compile_wgsl_module(WGSL_VERTEX).expect("compile vertex module");
    let (fs, _) = dev.compile_wgsl_module(WGSL_FRAGMENT).expect("compile fragment module");
    let unknown = dev.create_render_pipeline(pipeline_desc(vs, Some(GpuShaderId(u64::MAX)), false));
    assert!(
        matches!(&unknown, Err(GpuError::Validation(m)) if m.contains("fragment shader")),
        "an unknown fragment module must fail pipeline creation: {unknown:?}"
    );
    let pipe = dev.create_render_pipeline(pipeline_desc(vs, Some(fs), false)).expect("separate-module pipeline");
    let xf = buffer_with(dev, 16, GpuBufferUsage::UNIFORM, 0, &f32_bytes(&XF));
    let tint = buffer_with(dev, 512, GpuBufferUsage::UNIFORM, 256, &f32_bytes(&TINT));
    let tex = dev
        .create_texture(GpuTextureDesc {
            usage: GpuTextureUsage::TEXTURE_BINDING.union(GpuTextureUsage::COPY_DST),
            ..GpuTextureDesc::default()
        })
        .expect("create texture");
    dev.write_texture(
        GpuTextureWriteDst { texture: tex, mip_level: 0, origin: [0, 0, 0], aspect: GpuTextureAspect::All },
        &TEXEL,
        GpuTexDataLayout {
            offset: 0,
            bytes_per_row: Some(4),
            rows_per_image: Some(1),
            width: 1,
            height: 1,
            depth_or_array_layers: 1,
            flip_y: false,
            premultiply_alpha: false,
        },
    )
    .expect("write texture");
    WgslDraw { pipe, xf, tint, tex }
}

fn texture_binding(group: u32, binding: u32, texture: GpuTextureId) -> GpuResourceBinding {
    GpuResourceBinding::Texture {
        group,
        binding,
        texture,
        base_mip: 0,
        mip_count: 1,
        base_layer: 0,
        layer_count: 1,
        dimension: GpuTextureViewDimension::D2,
    }
}

/// The fragment module's bindings first, so only binding by `(group, binding)` lines them up.
fn wgsl_bindings(d: &WgslDraw, with_texture: bool) -> Vec<GpuResourceBinding> {
    let mut b = vec![
        GpuResourceBinding::Sampler { group: 1, binding: 1, sampler: GpuSamplerDesc::default() },
        GpuResourceBinding::UniformBuffer { group: 0, binding: 1, buffer: d.tint, offset: 256, size: Some(16) },
        GpuResourceBinding::UniformBuffer { group: 0, binding: 0, buffer: d.xf, offset: 0, size: None },
    ];
    if with_texture {
        b.insert(1, texture_binding(1, 0, d.tex));
    }
    b
}

fn wgsl_draw(dev: &mut HalGpuDevice, surf: GpuSurfaceId, d: &WgslDraw, with_texture: bool) -> Result<(), GpuError> {
    draw_pass(dev, surf, vec![GpuRenderPassCmd::SetPipeline(d.pipe), GpuRenderPassCmd::SetBindings(wgsl_bindings(d, with_texture))])
}

#[test]
fn wgsl_render_pipeline_with_separate_fragment_module_and_uniform_texture_bindings() {
    let backend = HalGpuBackend::new_headless();
    let mut dev = backend.create_hal_device("https://wgsl-render.example", Web3dApi::WebGpu).expect("headless device");
    let surf = canvas(&mut dev);
    let d = wgsl_draw_setup(&mut dev);
    wgsl_draw(&mut dev, surf, &d, true).expect("headless draw");

    let probe = dev.last_render_pass().expect("render pass probe");
    assert_eq!(probe.draws, 1);
    let xf = dev.read_hal_buffer(probe.ubufs[0], 0, 16).expect("read xf");
    assert_eq!(bytes_to_f32s(&xf), XF, "ubufs[0] is the vertex module's @group(0) @binding(0)");
    let tint = dev.read_hal_buffer(probe.ubufs[1], 0, 16).expect("read tint");
    assert_eq!(bytes_to_f32s(&tint), TINT, "ubufs[1] is the fragment module's @binding(1), read at offset 256");
    assert_eq!(probe.textures.len(), 1, "one sampled texture");
    assert_ne!(probe.textures[0], HalId::NONE, "the texture is bound, not a placeholder");
    let msg = validation_message(wgsl_draw(&mut dev, surf, &d, false), "draw without the texture");
    assert!(msg.contains("not bound"), "missing texture error: {msg}");

    let backend = HalGpuBackend::new();
    let mut dev = backend.create_hal_device("https://wgsl-render-live.example", Web3dApi::WebGpu).expect("live device");
    if dev.hal_dialect() != hal_dialect::MSL {
        return;
    }
    let surf = canvas(&mut dev);
    let d = wgsl_draw_setup(&mut dev);
    wgsl_draw(&mut dev, surf, &d, true).expect("live draw");
    assert_pixel_near(&center_pixel(&mut dev, surf), [200, 50, 50, 255], "texel times tint");
}

// --- WGSL compute ---

const WGSL_COMPUTE: &str = r#"
struct Params { scale: f32, bias: f32, pad: vec2<f32> };
@group(0) @binding(0) var<storage, read> src: array<f32>;
@group(0) @binding(1) var<storage, read_write> dst: array<f32>;
@group(1) @binding(0) var<uniform> params: Params;
@compute @workgroup_size(4)
fn main(@builtin(global_invocation_id) id: vec3<u32>) {
    let i = id.x;
    if (i < arrayLength(&dst)) {
        dst[i] = src[i] * params.scale + params.bias;
    }
}
"#;

const SRC_VALUES: [f32; 8] = [1.0, 2.0, 3.0, 4.0, 5.0, 6.0, 7.0, 8.0];
const PARAMS: [f32; 4] = [2.0, 1.0, 0.0, 0.0];

fn compute_run(dev: &mut HalGpuDevice, with_dst: bool) -> (Result<(), GpuError>, GpuBufferId) {
    let (shader, _) = dev.compile_wgsl_module(WGSL_COMPUTE).expect("compile compute module");
    let pipe = dev
        .create_compute_pipeline(GpuComputePipelineDesc { shader, entry_point: "main".into(), constants: Vec::new(), label: None })
        .expect("create compute pipeline");
    let src = buffer_with(dev, 512, GpuBufferUsage::STORAGE, 256, &f32_bytes(&SRC_VALUES));
    let dst = buffer_with(dev, 32, GpuBufferUsage::STORAGE.union(GpuBufferUsage::MAP_READ), 0, &[0; 32]);
    let params = buffer_with(dev, 512, GpuBufferUsage::UNIFORM, 256, &f32_bytes(&PARAMS));
    let mut bindings = vec![
        GpuResourceBinding::UniformBuffer { group: 1, binding: 0, buffer: params, offset: 256, size: Some(16) },
        // 48 bytes: src, dst and params bind 12, 8 and 4 words, so each word count is distinct.
        GpuResourceBinding::StorageBuffer { group: 0, binding: 0, buffer: src, offset: 256, size: Some(48), read_only: true },
    ];
    if with_dst {
        bindings.push(GpuResourceBinding::StorageBuffer { group: 0, binding: 1, buffer: dst, offset: 0, size: None, read_only: false });
    }
    let r = dev.submit(&[GpuCommand::ComputePass {
        label: None,
        commands: vec![
            GpuComputePassCmd::SetPipeline(pipe),
            GpuComputePassCmd::SetBindings(bindings),
            GpuComputePassCmd::DispatchWorkgroups { x: 2, y: 1, z: 1 },
        ],
    }]);
    (r, dst)
}

/// The word counts of `WGSL_COMPUTE`'s buffers (src, dst, params) in a dispatch's `params`,
/// each read at the byte offset the kernel compiled for `dev` reads it from.
fn bound_words(dev: &HalGpuDevice, params: &[u8]) -> Vec<u32> {
    let target = hal_dialect_to_shader_target(dev.hal_dialect());
    let stage = WgslStageSource { source: WGSL_COMPUTE, entry: Some("main"), overrides: &[] };
    let prog = compile_wgsl_compute_program(stage, target, &ShaderCompileLimits::DEFAULT).expect("compile kernel");
    let ct = match target {
        ShaderTargetDialect::Msl => ComputeTarget::Msl,
        ShaderTargetDialect::Hlsl => ComputeTarget::Hlsl,
        _ => ComputeTarget::Spirv,
    };
    let layout = kernel_layout(&prog.ir, ct).expect("kernel layout");
    prog.layout
        .resources
        .iter()
        .map(|r| {
            let wg = r.words_global.expect("a compute buffer carries its word count");
            let slot = layout.slots.iter().find(|s| s.global == wg && matches!(s.kind, ComputeSlotKind::Param { .. }));
            let off = slot.expect("word-count param slot").offset as usize;
            u32::from_le_bytes(params[off..off + 4].try_into().expect("4 bytes"))
        })
        .collect()
}

#[test]
fn wgsl_compute_pipeline_reflects_storage_and_uniform_bindings() {
    let backend = HalGpuBackend::new_headless();
    let mut dev = backend.create_hal_device("https://wgsl-compute.example", Web3dApi::WebGpu).expect("headless device");
    let (r, _) = compute_run(&mut dev, true);
    r.expect("headless dispatch");
    let probe = dev.last_compute_pass().expect("compute pass probe");
    assert_eq!(probe.dispatches, 1);
    assert_eq!(probe.buffers.len(), 3, "src, dst and the uniform block, in (group, binding) order");
    let src = dev.read_hal_buffer(probe.buffers[0], 0, 32).expect("read src view");
    assert_eq!(bytes_to_f32s(&src), SRC_VALUES, "src is bound at offset 256");
    let params = dev.read_hal_buffer(probe.buffers[2], 0, 16).expect("read params view");
    assert_eq!(bytes_to_f32s(&params), PARAMS, "the uniform block is bound at offset 256");
    // Each buffer's bound word count at its own param offset: src 48 bytes, dst 32 (what
    // arrayLength(&dst) reads), params 16.
    let w = bound_words(&dev, &probe.params);
    assert_eq!(w, [12, 8, 4], "word counts of src, dst and params at their kernel offsets: {:?}", words(&probe.params));
    let (r, _) = compute_run(&mut dev, false);
    let msg = validation_message(r, "dispatch without dst");
    assert!(msg.contains("not bound"), "missing storage buffer error: {msg}");

    let backend = HalGpuBackend::new();
    let mut dev = backend.create_hal_device("https://wgsl-compute-live.example", Web3dApi::WebGpu).expect("live device");
    if dev.hal_dialect() != hal_dialect::MSL {
        return;
    }
    let (r, dst) = compute_run(&mut dev, true);
    r.expect("live dispatch");
    let out = dev.read_buffer(dst, 0, 32).expect("read dst");
    let want: Vec<f32> = SRC_VALUES.iter().map(|v| v * 2.0 + 1.0).collect();
    assert_eq!(bytes_to_f32s(&out), want, "dst[i] = src[i] * scale + bias");
}

/// Two dispatches in one pass: the first writes `mid` bytes 256..288 through a 32-byte view;
/// the second reads `mid` from byte 256 through a 48-byte view into `out`, so it must see the
/// first's results. Returns the submit result, `mid` and `out`.
fn chained_run(dev: &mut HalGpuDevice) -> (Result<(), GpuError>, GpuBufferId, GpuBufferId) {
    let (shader, _) = dev.compile_wgsl_module(WGSL_COMPUTE).expect("compile compute module");
    let pipe = dev
        .create_compute_pipeline(GpuComputePipelineDesc { shader, entry_point: "main".into(), constants: Vec::new(), label: None })
        .expect("create compute pipeline");
    let readable = GpuBufferUsage::STORAGE.union(GpuBufferUsage::MAP_READ);
    let src = buffer_with(dev, 512, GpuBufferUsage::STORAGE, 256, &f32_bytes(&SRC_VALUES));
    let mid = buffer_with(dev, 512, readable, 256, &[0; 48]);
    let out = buffer_with(dev, 32, readable, 0, &[0; 32]);
    let params = buffer_with(dev, 512, GpuBufferUsage::UNIFORM, 256, &f32_bytes(&PARAMS));
    let p = GpuResourceBinding::UniformBuffer { group: 1, binding: 0, buffer: params, offset: 256, size: Some(16) };
    let storage = |binding, buffer, offset, size, read_only| GpuResourceBinding::StorageBuffer { group: 0, binding, buffer, offset, size, read_only };
    let first = vec![p.clone(), storage(0, src, 256, Some(32), true), storage(1, mid, 256, Some(32), false)];
    let second = vec![p, storage(0, mid, 256, Some(48), true), storage(1, out, 0, None, false)];
    let dispatch = GpuComputePassCmd::DispatchWorkgroups { x: 2, y: 1, z: 1 };
    let r = dev.submit(&[GpuCommand::ComputePass {
        label: None,
        commands: vec![
            GpuComputePassCmd::SetPipeline(pipe),
            GpuComputePassCmd::SetBindings(first),
            dispatch.clone(),
            GpuComputePassCmd::SetBindings(second),
            dispatch,
        ],
    }]);
    (r, mid, out)
}

#[test]
fn wgsl_compute_dispatch_reads_a_previous_dispatch_write_through_another_view() {
    let backend = HalGpuBackend::new_headless();
    let mut dev = backend.create_hal_device("https://wgsl-chain.example", Web3dApi::WebGpu).expect("headless device");
    chained_run(&mut dev).0.expect("headless chained dispatches");
    let probe = dev.last_compute_pass().expect("compute pass probe");
    assert_eq!(probe.dispatches, 2);
    assert_eq!(probe.segments, 2, "the second dispatch reads mid after the first's copy-back, in a new HAL pass");
    assert_eq!(bound_words(&dev, &probe.params), [12, 8, 4], "the second dispatch binds mid as 48 bytes, out as 32");

    let backend = HalGpuBackend::new();
    let mut dev = backend.create_hal_device("https://wgsl-chain-live.example", Web3dApi::WebGpu).expect("live device");
    if dev.hal_dialect() != hal_dialect::MSL {
        return;
    }
    let (r, mid, out) = chained_run(&mut dev);
    r.expect("live chained dispatches");
    let first: Vec<f32> = SRC_VALUES.iter().map(|v| v * 2.0 + 1.0).collect();
    let got = dev.read_buffer(mid, 256, 32).expect("read mid");
    assert_eq!(bytes_to_f32s(&got), first, "the first dispatch's writes reach mid at byte 256");
    let got = dev.read_buffer(out, 0, 32).expect("read out");
    let want: Vec<f32> = first.iter().map(|v| v * 2.0 + 1.0).collect();
    assert_eq!(bytes_to_f32s(&got), want, "the second dispatch reads the first's results");
}

// --- WebGL2 bindBufferRange ---

const GLSL_VERTEX: &str = "#version 300 es
layout(std140) uniform Xf { vec4 u_offset; vec4 u_color; };
void main() {
    vec2 p = vec2(gl_VertexID == 1 ? 3.0 : -1.0, gl_VertexID == 2 ? 3.0 : -1.0);
    gl_Position = vec4(p + u_offset.xy, 0.0, 1.0);
}
";

const GLSL_FRAGMENT: &str = "#version 300 es
precision highp float;
layout(std140) uniform Xf { vec4 u_offset; vec4 u_color; };
out vec4 o_color;
void main() { o_color = u_color; }
";

/// `Xf` at offset 256: no offset, red. At offset 0 (what an ignored offset reads): pushed off
/// screen, green.
const UBO_AT_256: [f32; 8] = [0.0, 0.0, 0.0, 0.0, 1.0, 0.0, 0.0, 1.0];
const UBO_AT_0: [f32; 8] = [5.0, 5.0, 0.0, 0.0, 0.0, 1.0, 0.0, 1.0];

struct GlDraw {
    pipe: GpuRenderPipelineId,
    ubo: GpuBufferId,
    ubo_slot: u32,
    inline: Vec<u8>,
}

fn gl_setup(dev: &mut HalGpuDevice) -> GlDraw {
    let (prog, refl) = dev
        .compile_webgl_program(WebGlProgramCompileReq {
            vertex_source: GLSL_VERTEX.into(),
            fragment_source: GLSL_FRAGMENT.into(),
            explicit_attrib_locations: Vec::new(),
            is_webgl2: true,
        })
        .expect("compile GLSL ES 3.00 program");
    let block = refl.uniform_blocks.iter().find(|b| b.name == "Xf").expect("Xf block reflected");
    let pipe = dev.create_render_pipeline(pipeline_desc(prog, None, true)).expect("WebGL pipeline");
    let mut ubo_bytes = f32_bytes(&UBO_AT_0);
    ubo_bytes.resize(256, 0);
    ubo_bytes.extend(f32_bytes(&UBO_AT_256));
    let ubo = buffer_with(dev, 512, GpuBufferUsage::UNIFORM, 0, &ubo_bytes);
    // The loose-uniform block carries the render target's y flip and height, as the WebGL
    // front end fills it.
    let mut inline = vec![0u8; refl.default_uniform_block_bytes as usize];
    if let Some(off) = refl.rt_uniform_offset {
        let off = off as usize;
        inline[off..off + 16].copy_from_slice(&f32_bytes(&[1.0, 32.0, 0.0, 1.0]));
    }
    if let Some(off) = refl.frag_y_uniform_offset {
        let off = off as usize;
        inline[off..off + 8].copy_from_slice(&f32_bytes(&[32.0, -1.0]));
    }
    GlDraw { pipe, ubo, ubo_slot: block.ubo_slot, inline }
}

fn gl_draw(dev: &mut HalGpuDevice, surf: GpuSurfaceId, d: &GlDraw, offset: u64, size: Option<u64>) -> Result<(), GpuError> {
    let mut bindings = vec![GpuResourceBinding::UniformBuffer { group: 0, binding: d.ubo_slot, buffer: d.ubo, offset, size }];
    if !d.inline.is_empty() {
        bindings.push(GpuResourceBinding::InlineUniforms { slot: 0, bytes: d.inline.clone() });
    }
    draw_pass(dev, surf, vec![
        GpuRenderPassCmd::SetPipeline(d.pipe),
        GpuRenderPassCmd::SetBindings(bindings),
    ])
}

#[test]
fn webgl2_bind_buffer_range_honors_nonzero_ubo_offset() {
    let backend = HalGpuBackend::new_headless();
    let mut dev = backend.create_hal_device("https://webgl-ubo.example", Web3dApi::WebGl2).expect("headless device");
    let surf = canvas(&mut dev);
    let d = gl_setup(&mut dev);
    gl_draw(&mut dev, surf, &d, 256, Some(32)).expect("headless draw");
    let probe = dev.last_render_pass().expect("render pass probe");
    assert_eq!(probe.draws, 1);
    let bound = dev.read_hal_buffer(probe.ubufs[0], 0, 32).expect("read bound UBO");
    assert_eq!(bytes_to_f32s(&bound), UBO_AT_256, "the UBO slot reads the range at offset 256");
    let past_end = validation_message(gl_draw(&mut dev, surf, &d, 768, None), "offset past the end");
    assert!(past_end.contains("offset"), "past-the-end offset error: {past_end}");
    let overflow = validation_message(gl_draw(&mut dev, surf, &d, 256, Some(512)), "range past the end");
    assert!(!overflow.is_empty());

    let backend = HalGpuBackend::new();
    let mut dev = backend.create_hal_device("https://webgl-ubo-live.example", Web3dApi::WebGl2).expect("live device");
    if dev.hal_dialect() != hal_dialect::MSL {
        return;
    }
    let surf = canvas(&mut dev);
    let d = gl_setup(&mut dev);
    gl_draw(&mut dev, surf, &d, 256, Some(32)).expect("live draw");
    assert_pixel_near(&center_pixel(&mut dev, surf), [255, 0, 0, 255], "u_color from offset 256");
}

// --- MSAA: loading a stored multisampled image into another resolve target ---

const WGSL_RED: &str = r#"
@vertex fn vs(@builtin(vertex_index) vi: u32) -> @builtin(position) vec4<f32> {
    return vec4<f32>(f32(i32(vi & 1u) * 4 - 1), f32(i32(vi >> 1u) * 4 - 1), 0.0, 1.0);
}
@fragment fn fs() -> @location(0) vec4<f32> { return vec4<f32>(1.0, 0.0, 0.0, 1.0); }
"#;

struct Msaa {
    pipe: GpuRenderPipelineId,
    ms: GpuTextureId,
    resolves: [GpuTextureId; 3],
}

fn msaa_setup(dev: &mut HalGpuDevice) -> Msaa {
    let (shader, _) = dev.compile_wgsl_module(WGSL_RED).expect("compile red module");
    let mut desc = pipeline_desc(shader, None, false);
    desc.sample_count = 4;
    desc.color_targets[0].format = GpuTextureFormat::Rgba8Unorm;
    let pipe = dev.create_render_pipeline(desc).expect("4x pipeline");
    let mut tex = |sample_count| {
        dev.create_texture(GpuTextureDesc {
            width: 8,
            height: 8,
            sample_count,
            format: GpuTextureFormat::Rgba8Unorm,
            usage: GpuTextureUsage::RENDER_ATTACHMENT.union(GpuTextureUsage::TEXTURE_BINDING).union(GpuTextureUsage::COPY_SRC),
            ..GpuTextureDesc::default()
        })
        .expect("create texture")
    };
    Msaa { pipe, ms: tex(4), resolves: [tex(1), tex(1), tex(1)] }
}

/// A pass on the multisampled texture resolving into `resolve`, drawing red when `draw`.
fn msaa_pass(dev: &mut HalGpuDevice, m: &Msaa, resolve: usize, load_op: GpuLoadOp<[f64; 4]>, store_op: GpuStoreOp, draw: bool) {
    let tex = |texture| GpuRenderTarget::Texture { texture, mip_level: 0, array_layer: 0 };
    let commands = if draw {
        vec![
            GpuRenderPassCmd::SetPipeline(m.pipe),
            GpuRenderPassCmd::Draw { vertex_count: 3, instance_count: 1, first_vertex: 0, first_instance: 0 },
        ]
    } else {
        Vec::new()
    };
    dev.submit(&[GpuCommand::RenderPass {
        label: None,
        color_attachments: vec![GpuColorAttachment {
            target: tex(m.ms),
            resolve_target: Some(tex(m.resolves[resolve])),
            load_op,
            store_op,
        }],
        depth_stencil_attachment: None,
        commands,
    }])
    .expect("msaa pass");
}

/// Pass 1 draws red and stores; pass 2 loads that image and resolves it into another texture;
/// pass 3 loads it again and discards; pass 4 loads the discarded (zeroed) image.
fn msaa_passes(dev: &mut HalGpuDevice, m: &Msaa, mut after: impl FnMut(&mut HalGpuDevice, usize)) {
    msaa_pass(dev, m, 0, GpuLoadOp::Clear([0.0, 0.0, 1.0, 1.0]), GpuStoreOp::Store, true);
    after(dev, 1);
    msaa_pass(dev, m, 1, GpuLoadOp::Load, GpuStoreOp::Store, false);
    after(dev, 2);
    msaa_pass(dev, m, 2, GpuLoadOp::Load, GpuStoreOp::Discard, false);
    after(dev, 3);
    msaa_pass(dev, m, 1, GpuLoadOp::Load, GpuStoreOp::Store, false);
    after(dev, 4);
}

#[test]
fn msaa_load_resolves_into_another_target_and_discard_drops_the_image() {
    let backend = HalGpuBackend::new_headless();
    let mut dev = backend.create_hal_device("https://msaa.example", Web3dApi::WebGpu).expect("headless device");
    let m = msaa_setup(&mut dev);
    msaa_passes(&mut dev, &m, |dev, pass| {
        let probe = dev.last_render_pass().expect("render pass probe");
        assert_eq!((probe.samples, probe.resolved.as_slice()), (4, &[true][..]), "pass {pass} renders 4x and resolves");
        assert_eq!(probe.msaa_store_copies, u32::from(pass != 3), "pass {pass}: only a Store keeps the image");
    });

    let backend = HalGpuBackend::new();
    let mut dev = backend.create_hal_device("https://msaa-live.example", Web3dApi::WebGpu).expect("live device");
    if dev.hal_dialect() != hal_dialect::MSL {
        return;
    }
    let m = msaa_setup(&mut dev);
    let resolves = m.resolves;
    let px = |dev: &mut HalGpuDevice, i: usize| {
        dev.readback_texture(ReadbackTarget::Texture { id: resolves[i], mip_level: 0, array_layer: 0 }, [4, 4, 1, 1])
            .expect("readback resolve target")
    };
    msaa_passes(&mut dev, &m, |dev, pass| match pass {
        1 => assert_pixel_near(&px(dev, 0), [255, 0, 0, 255], "pass 1 resolves the red draw"),
        2 => assert_pixel_near(&px(dev, 1), [255, 0, 0, 255], "pass 2 loads the stored image into a new target"),
        3 => assert_pixel_near(&px(dev, 2), [255, 0, 0, 255], "pass 3 loads it into a third target"),
        _ => assert_pixel_near(&px(dev, 1), [0, 0, 0, 0], "pass 4 loads the discarded image as zeros"),
    });
}
