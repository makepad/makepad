#![forbid(unsafe_code)]

//! Resource binding tests for `makepad-web-gpu-core`, each run headless (what a pass bound,
//! read back through the pass probe) and, on a Metal device (render ones also on Vulkan), live
//! (the pixels or buffer the GPU wrote):
//! - `wgsl_render_pipeline_with_separate_fragment_module_and_uniform_texture_bindings`
//! - `wgsl_compute_pipeline_reflects_storage_and_uniform_bindings`
//! - `wgsl_compute_dispatch_reads_a_previous_dispatch_write_through_another_view`
//! - `override_sized_workgroup_storage_is_checked_at_pipeline_creation`
//! - `wgsl_f16_storage_values_keep_their_layout_on_metal`
//! - `wgsl_values_and_effects_on_the_gpu`
//! - `storage_texture_writes_are_there_to_read`
//! - `webgl2_bind_buffer_range_honors_nonzero_ubo_offset`
//! - `msaa_load_resolves_into_another_target_and_discard_drops_the_image`
//! - `webgl_program_builds_the_vulkan_draw_payload`
//! - `webgl_attributes_instances_and_sampler_state_reach_the_gpu`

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
    GpuTextureDesc, GpuTextureDimension, GpuTextureFormat, GpuTextureId, GpuTextureUsage, GpuTextureViewDimension,
    GpuTextureWriteDst, GpuAddressMode, GpuVertexAttribute, GpuVertexBufferLayout, GpuVertexFormat,
    GpuVertexStepMode, ReadbackTarget, WebGlProgramCompileReq, Web3dApi,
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
        antialias: false,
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
        color_targets: vec![Some(GpuColorTargetState { format: GpuTextureFormat::Bgra8Unorm, ..GpuColorTargetState::default() })],
        sample_count: 1,
        sample_mask: u32::MAX,
        alpha_to_coverage: false,
        is_webgl,
        depth_slots: 0,
        label: None,
    }
}

fn draw_pass(dev: &mut HalGpuDevice, surf: GpuSurfaceId, mut commands: Vec<GpuRenderPassCmd>) -> Result<(), GpuError> {
    commands.push(GpuRenderPassCmd::Draw { vertex_count: 3, instance_count: 1, first_vertex: 0, first_instance: 0 });
    dev.submit(&[GpuCommand::RenderPass {
        label: None,
        color_attachments: vec![GpuColorAttachment {
            view_format: None,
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

#[test]
fn wgsl_render_interfaces_match_the_pipeline() {
    use makepad_web_gpu_core::{bind_layout::wgsl_render_binds, pipeline::VertexFetchLayout, spirv::spirv_render_payload};
    use makepad_web_types::{GpuBlendFactor, GpuBlendState, GpuColorWrite};

    let vs = r#"
        struct Out { @builtin(position) pos: vec4f, @location(0) uv: vec2f };
        @vertex fn vs(@location(0) pos: vec4f) -> Out {
            var out: Out;
            out.pos = pos;
            out.uv = pos.xy;
            return out;
        }"#;
    let fs = "@fragment fn fs(@location(0) uv: vec2f) -> @location(2) vec2f { return uv; }";
    let check = |desc: &GpuRenderPipelineDesc, fragment: &str| {
        wgsl_render_binds(vs, Some(fragment), desc, ShaderTargetDialect::SpirV, &ShaderCompileLimits::DEFAULT).map(|_| ())
    };
    let mut desc = pipeline_desc(GpuShaderId(1), Some(GpuShaderId(2)), false);
    desc.vertex_buffers.push(GpuVertexBufferLayout {
        array_stride: 4, step_mode: GpuVertexStepMode::Vertex,
        attributes: vec![GpuVertexAttribute { format: GpuVertexFormat::Unorm8x2, offset: 0, shader_location: 0 }],
    });
    let target = GpuColorTargetState { format: GpuTextureFormat::Rg8Unorm, ..Default::default() };
    desc.color_targets = vec![None, None, Some(target)];
    check(&desc, fs).expect("vertex components are filled and sparse fragment outputs match");
    desc.vertex_buffers[0].attributes[0].format = GpuVertexFormat::Uint8x2;
    assert!(validation_message(check(&desc, fs), "vertex type").contains("vertex input"));
    desc.vertex_buffers[0].attributes[0].format = GpuVertexFormat::Unorm8x2;
    let bad_input = "@fragment fn fs(@location(0) uv: vec3f) -> @location(2) vec2f { return uv.xy; }";
    assert!(validation_message(check(&desc, bad_input), "varying type").contains("fragment input"));
    let mut blend = GpuBlendState::default();
    blend.color.src_factor = GpuBlendFactor::SrcAlpha;
    for bad in [
        GpuColorTargetState { format: GpuTextureFormat::Rg8Uint, ..target },
        GpuColorTargetState { format: GpuTextureFormat::Rgba8Unorm, ..target },
        GpuColorTargetState { blend: Some(blend), ..target },
    ] {
        desc.color_targets[2] = Some(bad);
        assert!(validation_message(check(&desc, fs), "incompatible target").contains("fragment output"));
    }
    desc.color_targets = vec![Some(target)];
    assert!(validation_message(check(&desc, fs), "missing output").contains("write mask"));
    desc.color_targets[0] = Some(GpuColorTargetState { write_mask: GpuColorWrite::NONE, ..target });
    check(&desc, fs).expect("a target without an output can disable writes");
    // A storage image is one of a draw's textures, of the WGSL declaration's own format.
    let store = "@group(0) @binding(3) var dst: texture_storage_2d<rg32uint, write>;
        @fragment fn fs() { textureStore(dst, vec2u(0), vec4u(1)); }";
    let binds = wgsl_render_binds(vs, Some(store), &desc, ShaderTargetDialect::SpirV, &ShaderCompileLimits::DEFAULT).expect("a fragment storage image");
    assert_eq!((binds.layout.textures.as_slice(), binds.layout.storage_images), ([(0, 3)].as_slice(), true));
    let payload = spirv_render_payload(binds.ir.as_ref().unwrap(), &binds.interface, &VertexFetchLayout::of(&desc.vertex_buffers), desc.topology).expect("SPIR-V");
    assert_eq!(payload.textures, [makepad_hal::TEXTURE_SHAPE_STORAGE]);
    let declares = |op: u32, operands: &[u32]| {
        let mut at = 5;
        std::iter::from_fn(|| {
            let start = at;
            at += (*payload.fragment.get(start)? >> 16) as usize;
            Some(&payload.fragment[start..at])
        }).any(|inst| inst[0] & 0xffff == op && inst.ends_with(operands))
    };
    assert!(declares(25, &[1, 0, 0, 0, 2, 35]), "OpTypeImage: a 2D storage image of format Rg32ui");
    assert!(declares(17, &[49]), "OpCapability StorageImageExtendedFormats");
    assert!(declares(71, &[33, payload.texture_base]), "bound at the draw's texture slot");

    let masks = r#"
        struct Outputs { @location(0) color: vec4f, @builtin(sample_mask) mask: u32 }
        alias Result = Outputs;
        @fragment fn masked() -> Result { return Outputs(vec4f(1.0), 1u); }
        @fragment fn plain(@builtin(sample_mask) mask: u32) -> @location(0) vec4f { return vec4f(f32(mask)); }"#;
    desc.color_targets = vec![Some(GpuColorTargetState::default())];
    desc.sample_count = 4;
    desc.fragment_entry = Some("masked".into());
    check(&desc, masks).expect("mask output without alpha-to-coverage");
    desc.alpha_to_coverage = true;
    assert!(validation_message(check(&desc, masks), "conflicting sample coverage").contains("sample_mask"));
    desc.fragment_entry = Some("plain".into());
    check(&desc, masks).expect("only the chosen entry's outputs affect alpha-to-coverage");
}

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
        sampled_format: None,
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
    if !matches!(dev.hal_dialect(), hal_dialect::MSL | hal_dialect::SPIRV) {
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
    let target = hal_dialect_to_shader_target(dev.hal_dialect()).expect("a web shader dialect");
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

#[test]
fn override_sized_workgroup_storage_is_checked_at_pipeline_creation() {
    let backend = HalGpuBackend::new_headless();
    let mut dev = backend.create_hal_device("https://wgsl-wg-storage.example", Web3dApi::WebGpu).expect("headless device");
    let src = "override n: u32;\nvar<workgroup> d: array<vec4f, n>;\n@compute @workgroup_size(1) fn main() { _ = d[0]; }";
    let (shader, _) = dev.compile_wgsl_module(src).expect("n is the pipeline's");
    let mut pipe = |n: f64| dev.create_compute_pipeline(GpuComputePipelineDesc {
        shader, entry_point: "main".into(), constants: vec![("n".into(), n)], label: None,
    });
    pipe(1024.0).expect("1024 vec4s fill the 16384-byte default");
    let err = pipe(1025.0);
    assert!(matches!(&err, Err(GpuError::Validation(m)) if m.contains("maxComputeWorkgroupStorageSize")), "1025 vec4s: {err:?}");
}

const WGSL_F16: &str = r#"enable f16;
struct M { m: mat2x2<f16>, v: vec3<f16>, s: f16 }
@group(0) @binding(0) var<storage, read_write> halves: array<f16, 16>;
@group(0) @binding(1) var<storage, read_write> ms: array<M, 2>;
var<workgroup> wm: mat2x2h;
@compute @workgroup_size(16)
fn main(@builtin(local_invocation_index) i: u32) {
    halves[i] = f16(i);
    halves[i] += 0.5h;
    if (i == 0u) {
        wm = mat2x2(1.0h, 2.0h, 3.0h, 4.0h);
    }
    let m = workgroupUniformLoad(&wm);
    if (i == 1u) {
        ms[1].m = m;
        ms[1].m *= 2.0h;
        ms[1].v = vec3<f16>(5.0h, 6.0h, 7.0h);
        // u32 lanes: 4u / 8u is 0
        ms[1].s = ms[1].m[1][1] + f16(vec2(3u, 4u).y / 8u) + 0.5h;
    }
}
"#;

/// The IEEE half bits of `v`, a normal value a half holds exactly.
fn f16_bits(v: f32) -> u16 {
    let b = v.to_bits();
    let exp = ((b >> 23) & 0xff) + 15 - 127;
    (((b >> 16) & 0x8000) | (exp << 10) | ((b >> 13) & 0x3ff)) as u16
}

/// On Metal (`half`): sixteen invocations store (and add to) the adjacent halves of shared
/// words, an f16 matrix (an alias, built by an inferred constructor) passes through workgroup
/// memory by `workgroupUniformLoad`, is scaled in place by an f16, and a struct's f16 matrix,
/// vec3 and scalar land at their WGSL offsets.
#[test]
fn wgsl_f16_storage_values_keep_their_layout_on_metal() {
    let backend = HalGpuBackend::new();
    let mut dev = backend.create_hal_device("https://wgsl-f16.example", Web3dApi::WebGpu).expect("live device");
    if dev.hal_dialect() != hal_dialect::MSL {
        return;
    }
    let (shader, _) = dev.compile_wgsl_module(WGSL_F16).expect("compile f16 module");
    let pipe = dev
        .create_compute_pipeline(GpuComputePipelineDesc { shader, entry_point: "main".into(), constants: Vec::new(), label: None })
        .expect("f16 pipeline");
    let readable = GpuBufferUsage::STORAGE.union(GpuBufferUsage::MAP_READ);
    let halves = buffer_with(&mut dev, 32, readable, 0, &[0; 32]);
    let ms = buffer_with(&mut dev, 32, readable, 0, &[0; 32]);
    let storage = |binding, buffer| GpuResourceBinding::StorageBuffer { group: 0, binding, buffer, offset: 0, size: None, read_only: false };
    dev.submit(&[GpuCommand::ComputePass {
        label: None,
        commands: vec![
            GpuComputePassCmd::SetPipeline(pipe),
            GpuComputePassCmd::SetBindings(vec![storage(0, halves), storage(1, ms)]),
            GpuComputePassCmd::DispatchWorkgroups { x: 1, y: 1, z: 1 },
        ],
    }])
    .expect("f16 dispatch");
    let h = |vals: &[f32]| -> Vec<u8> { vals.iter().flat_map(|&v| f16_bits(v).to_le_bytes()).collect() };
    let want: Vec<f32> = (0..16).map(|i| i as f32 + 0.5).collect();
    assert_eq!(dev.read_buffer(halves, 0, 32).expect("read halves"), h(&want), "every invocation's half, none clobbered");
    let mut want = vec![0u8; 16];
    want.extend(h(&[2.0, 4.0, 6.0, 8.0, 5.0, 6.0, 7.0, 8.5]));
    assert_eq!(dev.read_buffer(ms, 0, 32).expect("read ms"), want, "ms[1]: m at byte 16, v at 24, s at 30");
}

const WGSL_VALUES: &str = r#"
struct Guarded { before: u32, data: array<u32, 3>, after: u32 }
@group(0) @binding(0) var<storage, read_write> out: array<u32>;
var<workgroup> swapped: atomic<u32>;
var<workgroup> whole: array<u32, 4>;
var<workgroup> guarded: Guarded;
var<private> count: u32;
override half = 0.5;
var<private> split = frexp(half * 20);
var<private> parts = modf(vec3(half, 2.5, half * -3));
fn last_part() -> f32 { return parts.fract.z + parts.whole.z; }
fn bump() -> u32 { count += 1; return count; }
@compute @workgroup_size(1) fn main() {
    let zero = out[31];
    atomicStore(&swapped, 5);
    let r = atomicCompareExchangeWeak(&swapped, 5u, 6u);
    out[0] = r.old_value * 10 + u32(r.exchanged);
    out[1] = atomicLoad(&swapped);
    out[2] = select(bump(), bump(), zero == 0) * 10 + count;
    out[3] = u32((bump() > 100) & (bump() > 0)) + count;
    out[4] = bump() * 10 + bump();
    whole = array(1, 2, 3, 0xfffffffe);
    var copy = whole;
    whole[zero + 1] = 9;
    out[5] = copy[zero + 1]; out[6] = copy[zero + 3];
    copy[0] = 7;
    whole = copy;
    out[7] = whole[zero] * 10 + whole[zero + 1];
    let big = 1e20 * f32(zero + 1);
    out[8] = u32(i32(big)); out[9] = u32(big); out[10] = u32(i32(-big));
    out[11] = bitcast<u32>(ldexp(0x1.8p127 * f32(zero + 1), -253 - i32(zero)));
    let bits = extractBits(vec2(0xabcdu, 0x1234u) + zero, 4u, 8u);
    out[12] = bits.x; out[13] = bits.y;
    var floats: array<f32, 2> = array(10, 3);
    out[14] = bitcast<u32>(floats[zero]);
    guarded.before = 42; guarded.after = 43;
    out[15] = guarded.data[zero - 1] + guarded.data[zero + 3];
    guarded.data[zero + 3] = 1;
    out[16] = guarded.after;
    let first = split;
    split = frexp(f32(zero + 3));
    split.exp += 1;
    out[17] = bitcast<u32>(first.fract); out[18] = u32(first.exp * 10 + split.exp);
    out[19] = bitcast<u32>(last_part()); out[20] = bitcast<u32>(parts.whole.y);
}
"#;

/// A swap happens once, operands with effects each run once and in order, whole arrays in
/// workgroup memory copy, conversions stay in range, and an index keeps to its own array.
#[test]
fn wgsl_values_and_effects_on_the_gpu() {
    let mut dev = HalGpuBackend::new().create_hal_device("https://wgsl-values.example", Web3dApi::WebGpu).expect("live device");
    if !matches!(dev.hal_dialect(), hal_dialect::MSL | hal_dialect::SPIRV) { return; }
    let (shader, _) = dev.compile_wgsl_module(WGSL_VALUES).expect("compile module");
    let pipe = dev
        .create_compute_pipeline(GpuComputePipelineDesc { shader, entry_point: "main".into(), constants: Vec::new(), label: None })
        .expect("pipeline");
    let out = buffer_with(&mut dev, 128, GpuBufferUsage::STORAGE.union(GpuBufferUsage::MAP_READ), 0, &[0; 128]);
    dev.submit(&[GpuCommand::ComputePass {
        label: None,
        commands: vec![
            GpuComputePassCmd::SetPipeline(pipe),
            GpuComputePassCmd::SetBindings(vec![GpuResourceBinding::StorageBuffer { group: 0, binding: 0, buffer: out, offset: 0, size: None, read_only: false }]),
            GpuComputePassCmd::DispatchWorkgroups { x: 1, y: 1, z: 1 },
        ],
    }])
    .expect("dispatch");
    let got = words(&dev.read_buffer(out, 0, 84).expect("read out"));
    assert_eq!(got[..5], [51, 6, 22, 4, 56], "the swap, then `select`, `&` and `+` of calls with effects");
    assert_eq!(got[5..8], [2, 0xffff_fffe, 72], "copies of a workgroup array");
    assert_eq!(got[8..11], [0x7fff_ff80, 0xffff_ff00, 0x8000_0000], "floats past the integer ranges");
    assert_eq!(got[11], 0x00c0_0000, "1.5 * 2^127 * 2^-253");
    assert_eq!(got[12..15], [0xbc, 0x23, 10f32.to_bits()], "bit fields by lane, an array of abstract integers as floats");
    assert_eq!(got[15..17], [0, 43], "indices past either end of a struct's array");
    assert_eq!(got[17..], [0.625f32.to_bits(), 43, (-1.5f32).to_bits(), 2f32.to_bits()], "`frexp` and `modf` results in module variables");
}

/// An invocation reads back what it wrote to a storage texture, and what its workgroup wrote
/// before a barrier.
#[test]
fn storage_texture_writes_are_there_to_read() {
    let mut dev = HalGpuBackend::new().create_hal_device("https://wgsl-texture-order.example", Web3dApi::WebGpu).expect("live device");
    if !matches!(dev.hal_dialect(), hal_dialect::MSL | hal_dialect::SPIRV) { return; }
    const WGSL: &str = r#"
        requires readonly_and_readwrite_storage_textures;
        @group(0) @binding(0) var image: texture_storage_2d<r32uint, read_write>;
        @group(0) @binding(1) var<storage, read_write> wrong: array<atomic<u32>, 2>;
        @compute @workgroup_size(16, 16) fn main(@builtin(global_invocation_id) id: vec3u, @builtin(local_invocation_index) at: u32) {
            let value = id.y * 256 + id.x + 1;
            textureStore(image, id.xy, vec4u(value));
            if textureLoad(image, id.xy).x != value { atomicAdd(&wrong[0], 1); }
            textureBarrier();
            let other = (id.xy & vec2u(0xfff0)) + vec2u(15 - at % 16, 15 - at / 16);
            if textureLoad(image, other).x != other.y * 256 + other.x + 1 { atomicAdd(&wrong[1], 1); }
        }"#;
    let (shader, _) = dev.compile_wgsl_module(WGSL).expect("compile module");
    let pipe = dev.create_compute_pipeline(GpuComputePipelineDesc { shader, entry_point: "main".into(), constants: Vec::new(), label: None }).expect("pipeline");
    let image = dev.create_texture(GpuTextureDesc {
        width: 256, height: 256, format: GpuTextureFormat::R32Uint, usage: GpuTextureUsage::STORAGE_BINDING, ..GpuTextureDesc::default()
    }).expect("storage texture");
    let wrong = buffer_with(&mut dev, 8, GpuBufferUsage::STORAGE.union(GpuBufferUsage::MAP_READ), 0, &[0; 8]);
    dev.submit(&[GpuCommand::ComputePass {
        label: None,
        commands: vec![
            GpuComputePassCmd::SetPipeline(pipe),
            GpuComputePassCmd::SetBindings(vec![
                GpuResourceBinding::Texture {
                    sampled_format: None, group: 0, binding: 0, texture: image, base_mip: 0, mip_count: 1,
                    base_layer: 0, layer_count: 1, dimension: GpuTextureViewDimension::D2,
                },
                GpuResourceBinding::StorageBuffer { group: 0, binding: 1, buffer: wrong, offset: 0, size: None, read_only: false },
            ]),
            GpuComputePassCmd::DispatchWorkgroups { x: 16, y: 16, z: 1 },
        ],
    }]).expect("dispatch");
    assert_eq!(words(&dev.read_buffer(wrong, 0, 8).expect("read counts")), [0, 0], "stale texels: an invocation's own, its workgroup's");
}

/// A draw reads the levels and layers of the bound view, and `textureDimensions` the size of
/// the level asked for.
#[test]
fn views_start_at_their_own_level_and_layer() {
    use GpuTextureViewDimension::{Cube, CubeArray, D2, D2Array, D3};
    let mut dev = HalGpuBackend::new().create_hal_device("https://wgsl-view-range.example", Web3dApi::WebGpu).expect("live device");
    if !matches!(dev.hal_dialect(), hal_dialect::MSL | hal_dialect::SPIRV) { return; }
    let surf = canvas(&mut dev);
    // Texture type and size, first layer and layers of the view, and a value with its expected
    // bytes: a texel of the view's level 1 (of layer or slice 1, of the +Y face), or its cubes.
    for (ty, dimension, [width, height, layers], [base_layer, layer_count], value, byte) in [
        ("texture_2d", D2, [24, 10, 3], [1, 1], "textureLoad(image, vec2u(2, 1), 1).r", 124),
        ("texture_2d_array", D2Array, [24, 10, 5], [1, 3], "textureLoad(image, vec2u(2, 1), 1, 1).r", 128),
        ("texture_cube", Cube, [24, 24, 8], [2, 6], "textureSampleLevel(image, near, vec3f(0, 1, 0), 1).r", 136),
        ("texture_cube_array", CubeArray, [24, 24, 14], [2, 12], "f32(textureNumLayers(image)) / 255", 2),
        ("texture_3d", D3, [24, 10, 16], [0, 1], "textureLoad(image, vec3u(2, 1, 1), 1).r", 124),
    ] {
        // The Vulkan HAL binds neither of these views.
        if matches!(dimension, CubeArray | D3) && dev.hal_dialect() == hal_dialect::SPIRV { continue; }
        let volume = dimension == D3;
        let wgsl = format!("
            @group(0) @binding(0) var image: {ty}<f32>;
            @group(0) @binding(1) var near: sampler;
            @vertex fn vs(@builtin(vertex_index) i: u32) -> @builtin(position) vec4f {{
                return vec4f(f32(i & 1) * 4 - 1, f32(i >> 1) * 4 - 1, 0, 1);
            }}
            @fragment fn fs() -> @location(0) vec4f {{
                let first = textureDimensions(image, 0);
                let second = textureDimensions(image, i32(first.x) - 11);
                let third = textureDimensions(image, 2u);
                let sizes = vec2u(first.x + {depth}, second.y + 16 * third.x);
                return select(vec4f(vec2f(sizes) / 255, {value}, 1), vec4f(), any(first != textureDimensions(image)));
            }}", depth = if volume { "16 * second.z" } else { "0" });
        let (shader, _) = dev.compile_wgsl_module(&wgsl).expect("compile module");
        let pipe = dev.create_render_pipeline(pipeline_desc(shader, Some(shader), false)).expect("pipeline");
        let texture = dev.create_texture(GpuTextureDesc {
            width, height, depth_or_array_layers: layers, mip_level_count: 4, format: GpuTextureFormat::Rgba8Unorm,
            dimension: if volume { GpuTextureDimension::D3 } else { GpuTextureDimension::D2 },
            usage: GpuTextureUsage::TEXTURE_BINDING.union(GpuTextureUsage::COPY_DST), ..GpuTextureDesc::default()
        }).expect("texture");
        for mip_level in 0..4 {
            let (w, h, n) = (width >> mip_level, height >> mip_level, if volume { layers >> mip_level } else { layers });
            let texels: Vec<u8> = (0..n).flat_map(|z| vec![(mip_level * 60 + z * 4) as u8; (w * h * 4) as usize]).collect();
            dev.write_texture(GpuTextureWriteDst { texture, mip_level, origin: [0; 3], aspect: GpuTextureAspect::All }, &texels, GpuTexDataLayout {
                offset: 0, bytes_per_row: Some(w * 4), rows_per_image: Some(h), width: w, height: h,
                depth_or_array_layers: n, flip_y: false, premultiply_alpha: false,
            }).expect("write level");
        }
        draw_pass(&mut dev, surf, vec![GpuRenderPassCmd::SetPipeline(pipe), GpuRenderPassCmd::SetBindings(vec![
            GpuResourceBinding::Texture {
                sampled_format: Some(GpuTextureFormat::Rgba8Unorm), group: 0, binding: 0, texture,
                base_mip: 1, mip_count: 3, base_layer, layer_count, dimension,
            },
            GpuResourceBinding::Sampler { group: 0, binding: 1, sampler: GpuSamplerDesc::default() },
        ])]).expect("draw");
        let depth = if volume { 16 * (layers >> 2) } else { 0 };
        let expected = [(width >> 1) + depth, (height >> 2) + 16 * (width >> 3), byte, 255].map(|v| v as u8);
        assert_pixel_near(&center_pixel(&mut dev, surf), expected, ty);
    }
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
    if !matches!(dev.hal_dialect(), hal_dialect::MSL | hal_dialect::SPIRV) {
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
    desc.color_targets[0] = Some(GpuColorTargetState { format: GpuTextureFormat::Rgba8Unorm, ..GpuColorTargetState::default() });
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
            view_format: None,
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
    let mut stored = None;
    msaa_passes(&mut dev, &m, |dev, pass| {
        let probe = dev.last_render_pass().expect("render pass probe");
        assert_eq!((probe.samples, probe.resolved.as_slice()), (4, &[true][..]), "pass {pass} renders 4x and resolves");
        assert_eq!(probe.color.len(), 1);
        assert_eq!(*stored.get_or_insert(probe.color[0]), probe.color[0], "pass {pass} must load the same sample storage");
        assert_eq!(probe.msaa_store_copies, u32::from(pass != 3), "pass {pass}: only a Store keeps the image");
    });

    let backend = HalGpuBackend::new();
    let mut dev = backend.create_hal_device("https://msaa-live.example", Web3dApi::WebGpu).expect("live device");
    if !matches!(dev.hal_dialect(), hal_dialect::MSL | hal_dialect::SPIRV) {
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

#[test]
fn metal_depth_only_pipeline_has_no_colour_attachment_for_unused_output() {
    use makepad_hal::buffers::Wire;
    use makepad_hal::types::PipelineDesc;
    use makepad_web_gpu_core::pipeline::{build_hal_render_pipeline, ShaderEntry, WgslShader};
    use makepad_web_types::GpuDepthStencilState;
    let shader = ShaderEntry::Wgsl(WgslShader { source: "
        @vertex fn vs() -> @builtin(position) vec4f { return vec4f(0, 0, 0, 1); }
        @fragment fn fs() -> @location(0) u32 { return 7u; }".into() });
    let mut desc = pipeline_desc(GpuShaderId(1), None, false);
    desc.depth_stencil = Some(GpuDepthStencilState { format: GpuTextureFormat::Depth24Plus, ..Default::default() });
    desc.color_targets.clear();
    let build = |desc: &GpuRenderPipelineDesc| {
        build_hal_render_pipeline(&shader, None, desc, hal_dialect::MSL, &ShaderCompileLimits::DEFAULT).unwrap()
    };
    assert_eq!(PipelineDesc::read(&build(&desc).blob).outputs, 0);
    desc.color_targets.push(Some(GpuColorTargetState { format: GpuTextureFormat::R32Uint, ..Default::default() }));
    assert_eq!(PipelineDesc::read(&build(&desc).blob).outputs, 1);
}

#[test]
fn webgl_pipeline_preserves_float_precision_on_metal() {
    use makepad_hal::buffers::Wire;
    use makepad_hal::types::{pipeline_flags, PipelineDesc};
    use makepad_web_gpu_core::pipeline::{build_hal_render_pipeline, ShaderEntry};
    let req = WebGlProgramCompileReq {
        vertex_source: "void main() { gl_Position = vec4(0.0); }".into(),
        fragment_source: "precision highp float; void main() { gl_FragColor = vec4(1.0); }".into(),
        explicit_attrib_locations: vec![], is_webgl2: false,
    };
    let limits = ShaderCompileLimits::DEFAULT;
    let shader = makepad_web_gpu_shader::compile_webgl_program(&req, ShaderTargetDialect::Msl, &limits).unwrap();
    let desc = pipeline_desc(GpuShaderId(1), None, true);
    let built = build_hal_render_pipeline(&ShaderEntry::WebGl(shader), None, &desc, hal_dialect::MSL, &limits).unwrap();
    assert_ne!(PipelineDesc::read(&built.blob).flags & pipeline_flags::PRECISE, 0);
}

// --- WebGL attributes, instances and sampler state on the GPU ---

const GLSL_STREAMS_VERTEX: &str = "#version 300 es
layout(location = 0) in vec2 a_pos;
layout(location = 2) in int a_one;
layout(location = 3) in vec3 a_tint;
layout(location = 5) in float a_shift;
out vec3 v_tint;
void main() {
    v_tint = a_tint * float(a_one);
    gl_Position = vec4(a_pos.x + a_shift, a_pos.y, 0.0, 1.0);
}
";

const GLSL_STREAMS_FRAGMENT: &str = "#version 300 es
precision highp float;
uniform sampler2D u_tex;
in vec3 v_tint;
out vec4 o_color;
void main() { o_color = vec4(texture(u_tex, vec2(-0.25, 0.5)).rgb * v_tint, 1.0); }
";

fn streams_pipeline_desc(shader: GpuShaderId) -> GpuRenderPipelineDesc {
    let attr = |shader_location, format, offset| GpuVertexAttribute { format, offset, shader_location };
    GpuRenderPipelineDesc {
        vertex_buffers: vec![
            GpuVertexBufferLayout { array_stride: 12, step_mode: GpuVertexStepMode::Vertex,
                attributes: vec![attr(0, GpuVertexFormat::Float32x2, 0), attr(2, GpuVertexFormat::Sint32, 8)] },
            GpuVertexBufferLayout { array_stride: 16, step_mode: GpuVertexStepMode::Instance { divisor: 1 },
                attributes: vec![attr(3, GpuVertexFormat::Float32x3, 0), attr(5, GpuVertexFormat::Float32, 12)] },
        ],
        ..pipeline_desc(shader, None, true)
    }
}

fn compile_streams_program(dev: &mut HalGpuDevice) -> (GpuShaderId, makepad_web_types::WebGlProgramReflection) {
    dev.compile_webgl_program(WebGlProgramCompileReq {
        vertex_source: GLSL_STREAMS_VERTEX.into(),
        fragment_source: GLSL_STREAMS_FRAGMENT.into(),
        explicit_attrib_locations: Vec::new(),
        is_webgl2: true,
    })
    .expect("compile the streams program")
}

/// The Vulkan payload of a WebGL program: per-vertex attributes as vec4 lanes, per-instance
/// ones from the instance buffer, and every resource on its own contiguous binding run.
#[test]
fn webgl_program_builds_the_vulkan_draw_payload() {
    use makepad_hal::buffers::PipelineBlob;
    use makepad_hal::spirv::SpirvPipeline;
    use makepad_hal::types::pipeline_binding;
    use makepad_web_gpu_core::pipeline::{build_hal_render_pipeline, ShaderEntry, VertexFetchLayout};
    let req = WebGlProgramCompileReq {
        vertex_source: GLSL_STREAMS_VERTEX.into(),
        fragment_source: GLSL_STREAMS_FRAGMENT.into(),
        explicit_attrib_locations: Vec::new(),
        is_webgl2: true,
    };
    let limits = ShaderCompileLimits::DEFAULT;
    let program = makepad_web_gpu_shader::compile_webgl_program(&req, ShaderTargetDialect::SpirV, &limits).expect("compile");
    let desc = streams_pipeline_desc(GpuShaderId(1));
    let fetch = VertexFetchLayout::of(&desc.vertex_buffers);
    assert_eq!(fetch.strides, [3, 4], "a_pos + a_one per vertex, a_tint + a_shift per instance");
    let built = build_hal_render_pipeline(&ShaderEntry::WebGl(program), None, &desc, hal_dialect::SPIRV, &limits).expect("SPIR-V pipeline");
    let blob = PipelineBlob::parse(&built.blob).expect("pipeline blob");
    let p = SpirvPipeline::decode(blob.code).expect("a HAL SPIR-V payload");
    assert_eq!((p.textures.as_slice(), p.samplers.len()), (&[0][..], 1), "one 2D texture and its sampler slot");
    let draw_call = blob.bindings[pipeline_binding::DRAW_CALL];
    assert!(draw_call < p.texture_base && p.texture_base < p.sampler_base && p.sampler_base < p.instance_binding,
        "uniforms {draw_call}, textures {}, samplers {}, instances {} each on their own bindings", p.texture_base, p.sampler_base, p.instance_binding);
    assert_eq!(blob.bindings[pipeline_binding::TEXTURES], 1);
    assert_eq!((blob.vertex_layout[0], blob.desc.instance_stride), (12, 4), "vertex bytes, instance words");
    // OpEntryPoint (opcode 15): execution model, function, then the name
    let entry = |stage: &[u32], name: &str| {
        let mut at = 5;
        while at < stage.len() {
            let (count, op) = ((stage[at] >> 16) as usize, stage[at] & 0xffff);
            if op == 15 {
                let bytes: Vec<u8> = stage[at + 3..at + count].iter().flat_map(|w| w.to_le_bytes()).collect();
                return bytes.split(|b| *b == 0).next() == Some(name.as_bytes());
            }
            at += count.max(1);
        }
        false
    };
    assert!(entry(&p.vertex, "vertex_main") && entry(&p.fragment, "fragment_main"), "the entry points the HAL names");
    // The full Vulkan payload must keep sample results and image component types in sync.
    let req = WebGlProgramCompileReq {
        fragment_source: GLSL_STREAMS_FRAGMENT.replace("uniform sampler2D", "precision highp usampler2D;\nuniform usampler2D")
            .replace("texture(u_tex, vec2(-0.25, 0.5)).rgb", "vec3(texture(u_tex, vec2(0.5)).rgb)"),
        ..req
    };
    let program = makepad_web_gpu_shader::compile_webgl_program(&req, ShaderTargetDialect::SpirV, &limits).expect("compile the usampler2D program");
    let built = build_hal_render_pipeline(&ShaderEntry::WebGl(program), None, &desc, hal_dialect::SPIRV, &limits).expect("integer pipeline");
    let blob = PipelineBlob::parse(&built.blob).unwrap();
    let p = SpirvPipeline::decode(blob.code).unwrap();
    use makepad_shader::spirv::*;
    let mut uint = None;
    let mut image = None;
    let mut vector = None;
    let mut sampled_image = None;
    let mut reads = 0;
    let mut at = 5;
    while at < p.fragment.len() {
        let start = at;
        at += (p.fragment[at] >> 16) as usize;
        match (p.fragment[start] & 0xffff, &p.fragment[start + 1..at]) {
            (OP_TYPE_INT, &[id, 32, 0]) => uint = Some(id),
            (OP_TYPE_VECTOR, &[id, sc, 4]) if Some(sc) == uint => vector = Some(id),
            (OP_TYPE_IMAGE, &[id, sc, DIM_2D, ..]) if Some(sc) == uint => image = Some(id),
            (OP_TYPE_SAMPLED_IMAGE, &[id, ty]) if Some(ty) == image => sampled_image = Some(id),
            (OP_SAMPLED_IMAGE, &[ty, ..]) => assert_eq!(Some(ty), sampled_image),
            (OP_IMAGE_SAMPLE_IMPLICIT_LOD, &[ty, ..]) => {
                assert_eq!(Some(ty), vector);
                reads += 1;
            }
            _ => {}
        }
    }
    assert!(sampled_image.is_some() && reads > 0);
}

fn webgl_fullscreen(dev: &mut HalGpuDevice, fragment: &str) -> (GpuRenderPipelineId, GpuResourceBinding) {
    let (shader, uniforms) = fullscreen_program(dev, fragment);
    (dev.create_render_pipeline(pipeline_desc(shader, None, true)).unwrap(), uniforms)
}

fn fullscreen_program(dev: &mut HalGpuDevice, fragment: &str) -> (GpuShaderId, GpuResourceBinding) {
    let (shader, refl) = dev.compile_webgl_program(WebGlProgramCompileReq {
        vertex_source: "#version 300 es
            void main() {
                gl_Position = vec4(gl_VertexID == 1 ? 3.0 : -1.0, gl_VertexID == 2 ? 3.0 : -1.0, 0.0, 1.0);
            }".into(),
        fragment_source: fragment.into(),
        explicit_attrib_locations: vec![], is_webgl2: true,
    }).expect("compile fullscreen program");
    let mut inline = vec![0u8; refl.default_uniform_block_bytes as usize];
    let off = refl.rt_uniform_offset.unwrap() as usize;
    inline[off..off + 16].copy_from_slice(&f32_bytes(&[1.0, 32.0, 0.0, 1.0]));
    (shader, GpuResourceBinding::InlineUniforms { slot: 0, bytes: inline })
}

#[test]
fn webgl_pipeline_results_survive_out_of_order_collection_and_cancellation() {
    use makepad_web_types::GpuBackend;
    let backend = HalGpuBackend::new();
    let mut dev = backend.create_hal_device("https://pipeline.example", Web3dApi::WebGl2).unwrap();
    if !matches!(dev.hal_dialect(), hal_dialect::MSL | hal_dialect::SPIRV) || dev.is_headless() { return; }
    let surf = canvas(&mut dev);
    let (shader, uniforms) = fullscreen_program(&mut dev, "#version 300 es
        precision highp float; out vec4 color;
        void main() { color = vec4(0.0, 1.0, 0.0, 1.0); }");
    let first = dev.begin_render_pipeline(pipeline_desc(shader, None, true)).unwrap();
    let cancelled = dev.begin_render_pipeline(pipeline_desc(shader, None, true)).unwrap();
    let last = dev.begin_render_pipeline(pipeline_desc(shader, None, true)).unwrap();
    dev.destroy_render_pipeline(cancelled);
    dev.finish_render_pipeline(last).unwrap();
    let commands = || vec![GpuRenderPassCmd::SetPipeline(first), GpuRenderPassCmd::SetBindings(vec![uniforms.clone()])];
    assert!(matches!(draw_pass(&mut dev, surf, commands()), Err(GpuError::Validation(_))));
    dev.finish_render_pipeline(first).unwrap();
    draw_pass(&mut dev, surf, commands()).unwrap();
    assert_eq!(center_pixel(&mut dev, surf), [0, 255, 0, 255]);
    dev.destroy_render_pipeline(first);
    dev.destroy_render_pipeline(last);
    assert_eq!(backend.stats_snapshot().origins[0].pipelines, 0);
    println!("Verified deferred pipelines and readback on {}", backend.backend_name());
}

#[test]
fn webgl_highp_float_range_and_classification() {
    let backend = HalGpuBackend::new();
    let mut dev = backend.create_hal_device("https://webgl-float.example", Web3dApi::WebGl2).expect("live device");
    if !matches!(dev.hal_dialect(), hal_dialect::MSL | hal_dialect::SPIRV) { return; }
    let surf = canvas(&mut dev);
    let (pipe, uniforms) = webgl_fullscreen(&mut dev, &format!("#version 300 es
        precision highp float; uniform float u; out vec4 color;
        void main() {{
            float pos = 1.0e2048 - u;
            float neg = -1.0e2048 + u;
            if (gl_FragCoord.x < 1.0)
                color = vec4(isinf(1.0e40), isinf(1.0e2147483649), 1.0e-50 == 0.0, 1.0);
            else if (gl_FragCoord.x < 2.0)
                color = vec4(0.{zeros}1e101, 1{zeros}.0e-100, !isnan(u), 1.0);
            else if (gl_FragCoord.x < 3.0)
                color = vec4(isinf(pos), pos > 0.0, isinf(pos) && pos > 0.0, 1.0);
            else
                color = vec4(isinf(neg), neg < 0.0, isinf(neg) && neg < 0.0, 1.0);
        }}", zeros = "0".repeat(100)));
    draw_pass(&mut dev, surf, vec![GpuRenderPassCmd::SetPipeline(pipe), GpuRenderPassCmd::SetBindings(vec![uniforms])]).unwrap();
    let pixels = dev.readback_texture(ReadbackTarget::Canvas(surf), [0, 0, 4, 1]).unwrap();
    assert_eq!(pixels, [255; 16], "RGBA groups: overflow/huge exponent/underflow, small/large mantissa/finite, positive and negative infinity (class/sign/both)");
}

#[test]
fn webgl_matrix_functions_compute_their_values() {
    let backend = HalGpuBackend::new();
    let mut dev = backend.create_hal_device("https://webgl-matrix.example", Web3dApi::WebGl2).expect("live device");
    if !matches!(dev.hal_dialect(), hal_dialect::MSL | hal_dialect::SPIRV) { return; }
    let surf = canvas(&mut dev);
    let (pipe, uniforms) = webgl_fullscreen(&mut dev, "#version 300 es
        precision highp float; out vec4 color;
        void main() {
            float a = gl_FragCoord.x + 0.5;
            mat4 m = mat4(a, 2.0, 0.0, 1.0,  0.0, 3.0, a, 0.0,  2.0, 0.0, 1.0, 1.0,  0.0, 1.0, 0.0, 2.0);
            mat2x3 t = mat2x3(a, 2.0, 3.0, 4.0, 5.0, 6.0);
            color = vec4(abs(determinant(m) - 13.0) < 1e-4, abs(determinant(mat3(m)) - 7.0) < 1e-4,
                transpose(t)[2] == vec2(3.0, 6.0), abs(inverse(m)[0][0] * 13.0 - 7.0) < 1e-4);
        }");
    draw_pass(&mut dev, surf, vec![GpuRenderPassCmd::SetPipeline(pipe), GpuRenderPassCmd::SetBindings(vec![uniforms])]).unwrap();
    let pixel = dev.readback_texture(ReadbackTarget::Canvas(surf), [0, 0, 1, 1]).unwrap();
    assert_eq!(pixel, [255; 4], "determinants of four and three columns, transpose, inverse");
}

#[test]
fn webgl_vulkan_uint_sampler_reads_every_unsigned_format() {
    use makepad_web_types::GpuBackend;
    let backend = HalGpuBackend::new();
    let mut dev = backend.create_hal_device("https://webgl-uint.example", Web3dApi::WebGl2).expect("live device");
    if dev.hal_dialect() != hal_dialect::SPIRV { return; }
    let surf = canvas(&mut dev);
    let (pipe, uniforms) = webgl_fullscreen(&mut dev, "#version 300 es
        precision highp float; uniform highp usampler2D t; out vec4 color;
        void main() { color = vec4(vec3(texture(t, vec2(0.5)).rgb) / 255.0, 1.0); }");
    let mut upload = |format, rgba: [u8; 4]| {
        let texture = dev.create_texture(GpuTextureDesc {
            format, usage: GpuTextureUsage::TEXTURE_BINDING.union(GpuTextureUsage::COPY_DST),
            ..GpuTextureDesc::default()
        }).unwrap();
        dev.write_texture(GpuTextureWriteDst { texture, mip_level: 0, origin: [0; 3], aspect: GpuTextureAspect::All },
            &rgba, GpuTexDataLayout { offset: 0, bytes_per_row: Some(4), rows_per_image: Some(1), width: 1, height: 1,
                depth_or_array_layers: 1, flip_y: false, premultiply_alpha: false }).unwrap();
        texture
    };
    let red = upload(GpuTextureFormat::R32Uint, [200, 0, 0, 0]);
    let green = upload(GpuTextureFormat::Rgba8Uint, [0, 240, 0, 255]);
    for (tex, pixel) in [(red, [200, 0, 0, 255]), (green, [0, 240, 0, 255]), (red, [200, 0, 0, 255])] {
        draw_pass(&mut dev, surf, vec![GpuRenderPassCmd::SetPipeline(pipe), GpuRenderPassCmd::SetBindings(vec![
            texture_binding(0, 0, tex),
            GpuResourceBinding::Sampler { group: 0, binding: 0, sampler: GpuSamplerDesc::default() },
            uniforms.clone(),
        ])]).expect("draw unsigned texel");
        assert_pixel_near(&center_pixel(&mut dev, surf), pixel, "unsigned sampler");
        assert_eq!(backend.stats_snapshot().origins[0].pipelines, 1, "one pipeline reads them all");
    }
}

/// Two instances, each with its own tint and x shift, over a vertex stream with a float and an
/// int attribute; the texture is read at u = -0.25 through the draw's REPEAT sampler (white;
/// clamped it would read the black texel 0).
#[test]
fn webgl_attributes_instances_and_sampler_state_reach_the_gpu() {
    let backend = HalGpuBackend::new();
    let mut dev = backend.create_hal_device("https://webgl-streams.example", Web3dApi::WebGl2).expect("live device");
    if !matches!(dev.hal_dialect(), hal_dialect::MSL | hal_dialect::SPIRV) {
        return;
    }
    let surf = canvas(&mut dev);
    let (shader, refl) = compile_streams_program(&mut dev);
    let pipe = dev.create_render_pipeline(streams_pipeline_desc(shader)).expect("streams pipeline");
    let mut verts = Vec::new();
    for (x, y) in [(-0.5f32, -1.0f32), (0.5, -1.0), (0.5, 1.0), (-0.5, -1.0), (0.5, 1.0), (-0.5, 1.0)] {
        verts.extend(f32_bytes(&[x, y]));
        verts.extend(1i32.to_le_bytes());
    }
    let vb = buffer_with(&mut dev, verts.len() as u64, GpuBufferUsage::VERTEX, 0, &verts);
    let inst = f32_bytes(&[1.0, 0.0, 0.0, -0.5, 0.0, 1.0, 0.0, 0.5]);
    let ib = buffer_with(&mut dev, inst.len() as u64, GpuBufferUsage::VERTEX, 0, &inst);
    let tex = dev
        .create_texture(GpuTextureDesc {
            width: 2,
            usage: GpuTextureUsage::TEXTURE_BINDING.union(GpuTextureUsage::COPY_DST),
            ..GpuTextureDesc::default()
        })
        .expect("create texture");
    let layout = GpuTexDataLayout { offset: 0, bytes_per_row: Some(8), rows_per_image: Some(1), width: 2, height: 1,
        depth_or_array_layers: 1, flip_y: false, premultiply_alpha: false };
    dev.write_texture(GpuTextureWriteDst { texture: tex, mip_level: 0, origin: [0, 0, 0], aspect: GpuTextureAspect::All },
        &[0, 0, 0, 255, 255, 255, 255, 255], layout).expect("write texture");
    let mut inline = vec![0u8; refl.default_uniform_block_bytes as usize];
    if let Some(off) = refl.rt_uniform_offset {
        inline[off as usize..off as usize + 16].copy_from_slice(&f32_bytes(&[1.0, 32.0, 0.0, 1.0]));
    }
    let repeat = GpuSamplerDesc { address_mode_u: GpuAddressMode::Repeat, ..GpuSamplerDesc::default() };
    let mut bindings = vec![texture_binding(0, 0, tex), GpuResourceBinding::Sampler { group: 0, binding: 0, sampler: repeat }];
    if !inline.is_empty() {
        bindings.push(GpuResourceBinding::InlineUniforms { slot: 0, bytes: inline });
    }
    dev.submit(&[GpuCommand::RenderPass {
        label: None,
        color_attachments: vec![GpuColorAttachment {
            view_format: None,
            target: GpuRenderTarget::Canvas(surf),
            resolve_target: None,
            load_op: GpuLoadOp::Clear([0.0, 0.0, 1.0, 1.0]),
            store_op: GpuStoreOp::Store,
        }],
        depth_stencil_attachment: None,
        commands: vec![
            GpuRenderPassCmd::SetPipeline(pipe),
            GpuRenderPassCmd::SetBindings(bindings),
            GpuRenderPassCmd::SetVertexBuffer { slot: 0, buffer: vb, offset: 0, size: None },
            GpuRenderPassCmd::SetVertexBuffer { slot: 1, buffer: ib, offset: 0, size: None },
            GpuRenderPassCmd::Draw { vertex_count: 6, instance_count: 2, first_vertex: 0, first_instance: 0 },
        ],
    }])
    .expect("draw two instances");
    let px = |dev: &mut HalGpuDevice, x| dev.readback_texture(ReadbackTarget::Canvas(surf), [x, 16, 1, 1]).expect("readback");
    assert_pixel_near(&px(&mut dev, 8), [255, 0, 0, 255], "instance 0: red on the left");
    assert_pixel_near(&px(&mut dev, 24), [0, 255, 0, 255], "instance 1: green on the right");
}

#[test]
fn webgl_volume_wrap_selects_the_sampled_slice() {
    let backend = HalGpuBackend::new();
    let mut dev = backend.create_hal_device("https://volume.example", Web3dApi::WebGl2).expect("live device");
    if !matches!(dev.hal_dialect(), hal_dialect::MSL | hal_dialect::SPIRV) {
        return;
    }
    let surf = canvas(&mut dev);
    let (shader, refl) = dev.compile_webgl_program(WebGlProgramCompileReq {
        vertex_source: "#version 300 es
void main() {
    vec2 p = vec2(gl_VertexID == 1 ? 3.0 : -1.0, gl_VertexID == 2 ? 3.0 : -1.0);
    gl_Position = vec4(p, 0.0, 1.0);
}".into(),
        fragment_source: "#version 300 es
precision highp float;
uniform highp sampler3D tex;
out vec4 color;
void main() { color = texture(tex, vec3(0.5, 0.5, -0.25)); }".into(),
        explicit_attrib_locations: vec![], is_webgl2: true,
    }).expect("compile volume sample");
    let pipe = dev.create_render_pipeline(pipeline_desc(shader, None, true)).expect("volume pipeline");
    let texture = dev.create_texture(GpuTextureDesc {
        dimension: makepad_web_types::GpuTextureDimension::D3,
        depth_or_array_layers: 2,
        ..GpuTextureDesc::default()
    }).expect("volume");
    let layout = GpuTexDataLayout { offset: 0, bytes_per_row: Some(4), rows_per_image: Some(1), width: 1, height: 1,
        depth_or_array_layers: 2, flip_y: false, premultiply_alpha: false };
    dev.write_texture(GpuTextureWriteDst { texture, mip_level: 0, origin: [0; 3], aspect: GpuTextureAspect::All },
        &[255, 0, 0, 255, 0, 255, 0, 255], layout).expect("red and green slices");
    let mut bytes = vec![0; refl.default_uniform_block_bytes as usize];
    let rt = refl.rt_uniform_offset.unwrap() as usize;
    bytes[rt..rt + 16].copy_from_slice(&f32_bytes(&[1.0, 32.0, 0.0, 1.0]));
    for (address_mode_w, pixel) in [
        (GpuAddressMode::Repeat, [0, 255, 0, 255]),
        (GpuAddressMode::MirrorRepeat, [255, 0, 0, 255]),
        (GpuAddressMode::ClampToEdge, [255, 0, 0, 255]),
    ] {
        let sampler = GpuSamplerDesc { address_mode_w, ..GpuSamplerDesc::default() };
        let bindings = vec![
            GpuResourceBinding::Texture { sampled_format: None, group: 0, binding: 0, texture, base_mip: 0, mip_count: 1,
                base_layer: 0, layer_count: 1, dimension: GpuTextureViewDimension::D3 },
            GpuResourceBinding::Sampler { group: 0, binding: 0, sampler },
            GpuResourceBinding::InlineUniforms { slot: 0, bytes: bytes.clone() },
        ];
        draw_pass(&mut dev, surf, vec![
            GpuRenderPassCmd::SetPipeline(pipe),
            GpuRenderPassCmd::SetBindings(bindings),
        ]).expect("draw volume slice");
        assert_pixel_near(&center_pixel(&mut dev, surf), pixel, "volume slice");
    }
}

#[test]
fn float32_targets_blend_where_the_backend_says_so() {
    use makepad_web_types::{GpuBackend, GpuBlendComponent, GpuBlendFactor, GpuBlendState};
    let backend = HalGpuBackend::new();
    let mut dev = backend.create_hal_device("https://webgpu-float-blend.example", Web3dApi::WebGpu).expect("live device");
    if !matches!(dev.hal_dialect(), hal_dialect::MSL | hal_dialect::SPIRV) || !backend.blends_float32() { return; }
    assert_eq!(backend.stats_snapshot().total_contexts, 1, "asking leaves no device behind");
    let (shader, _) = dev.compile_wgsl_module("@vertex fn vs(@builtin(vertex_index) i: u32) -> @builtin(position) vec4f {
            return vec4f(select(-1.0, 3.0, i == 1), select(-1.0, 3.0, i == 2), 0, 1);
        } @fragment fn fs() -> @location(0) vec4f { return vec4f(1000.5, -2, 0.25, 1); }").unwrap();
    let add = GpuBlendComponent { dst_factor: GpuBlendFactor::One, ..Default::default() };
    for (format, channels) in [(GpuTextureFormat::R32Float, 1), (GpuTextureFormat::Rg32Float, 2), (GpuTextureFormat::Rgba32Float, 4)] {
        let mut desc = pipeline_desc(shader, None, false);
        desc.color_targets = vec![Some(GpuColorTargetState {
            format, blend: Some(GpuBlendState { color: add, alpha: add }), ..GpuColorTargetState::default()
        })];
        let pipe = dev.create_render_pipeline(desc).expect("blending pipeline");
        let texture = dev.create_texture(GpuTextureDesc {
            format, usage: GpuTextureUsage::RENDER_ATTACHMENT.union(GpuTextureUsage::COPY_SRC), ..GpuTextureDesc::default()
        }).unwrap();
        let draw = GpuRenderPassCmd::Draw { vertex_count: 3, instance_count: 1, first_vertex: 0, first_instance: 0 };
        dev.submit(&[GpuCommand::RenderPass {
            label: None,
            color_attachments: vec![GpuColorAttachment {
                view_format: None, target: GpuRenderTarget::Texture { texture, mip_level: 0, array_layer: 0 },
                resolve_target: None, load_op: GpuLoadOp::Clear([0.5, 0.0, 0.0, 0.0]), store_op: GpuStoreOp::Store,
            }],
            depth_stencil_attachment: None,
            commands: vec![GpuRenderPassCmd::SetPipeline(pipe), draw.clone(), draw],
        }]).expect("blended draws");
        let pixel = dev.readback_texture(ReadbackTarget::Texture { id: texture, mip_level: 0, array_layer: 0 }, [0, 0, 1, 1]).unwrap();
        assert_eq!(bytes_to_f32s(&pixel)[..channels], [2001.5, -4.0, 0.5, 2.0][..channels], "{format:?}");
    }
}

/// The numeric builtins made from simpler operations, and abstract arguments beside run-time ones.
#[test]
fn wgsl_numeric_builtins_compute_their_values() {
    let backend = HalGpuBackend::new();
    let mut dev = backend.create_hal_device("https://webgpu-math.example", Web3dApi::WebGpu).expect("live device");
    if !matches!(dev.hal_dialect(), hal_dialect::MSL | hal_dialect::SPIRV) { return; }
    let x = [0.75f32, -1.5, 2.25, 3.0, 0.5, -0.25, 100.0, 1.0e-3];
    // Each line stores one value; a float is within 2e-6 of the one expected, relatively.
    let cases: &[(&str, f64)] = &[
        ("max(0, x[0])", 0.75), ("pow(2, x[4])", 2f64.sqrt()), ("mix(0, 2, x[0])", 1.5), ("clamp(x[2], 0, 1)", 1.0),
        ("step(1, x[2])", 1.0), ("fma(2, x[0], 1)", 2.5), ("select(1, x[0], x[0] > 0)", 0.75), ("(vec2(1, 2) * v.xy).y", -3.0),
        ("max(vec2(0), v.xy).x", 0.75), ("length(x[1])", 1.5), ("distance(x[0], x[1])", 2.25), ("length(vec2(x[3], 4))", 5.0),
        ("degrees(x[4])", 0.5f64.to_degrees()), ("radians(x[6])", 100f64.to_radians()),
        ("transpose(m)[0][1]", 3.0), ("transpose(m)[1][0]", -1.5), ("determinant(mat2x2f(x[0], x[1], x[2], x[3]))", 5.625),
        ("determinant(mat3x3f(v, vec3f(x[3], 1, 0), vec3f(0, x[4], 1)))", 0.75 + 4.5 + 2.25 * 1.5),
        ("determinant(mat4x4f(vec4f(v, 1), vec4f(2, x[4], 0, 1), vec4f(0, 1, x[3], 0), vec4f(1, 0, 1, x[3])))", 34.375),
        ("reflect(v.xy, vec2(0, 1)).y", 1.5), ("faceForward(v, v, v).x", -0.75), ("faceForward(v, -v, v).x", 0.75),
        ("refract(vec2(0.6, -0.8), vec2(0, x[7] * 1000), x[4]).x", 0.3), ("refract(vec2(0.6, -0.8), vec2(0, x[7] * 1000), x[4]).y", -(0.91f64.sqrt())),
        ("refract(vec2(0.8, -0.6), vec2(0, x[7] * 1000), x[3]).x", 0.0),
        ("ldexp(x[0], 3)", 6.0), ("ldexp(x[0], i32(x[6]) + 27)", 0.75 * 2f64.powi(127)), ("ldexp(vec2(x[2]), vec2(-130, 1)).y", 4.5),
        ("ldexp(x[0] * 1.0e38, -i32(x[6]) - 100)", 0.75e38 * 2f64.powi(-200)),
        ("quantizeToF16(x[7]) * 1000", 1.0004043579101562), ("quantizeToF16(v * x[7]).y * 1000", -1.5001296997070312),
        ("quantizeToF16(x[7] * 0.01) * 100000", 1.0013580322265625), ("quantizeToF16(v).z", 2.25),
        ("f32(pack4x8snorm(vec4f(v, 9)) >> 8)", 0x7f7f81 as f64), ("f32(pack4x8unorm(vec4f(x[4], v.xyz)) & 0xffffff)", 0x00bf80 as f64),
        ("f32(pack2x16snorm(v.xy))", 0x8001_6000u32 as f32 as f64), ("f32(pack2x16unorm(vec2f(x[0], x[5])))", 49151.0),
        ("f32(countTrailingZeros(u32(x[6])))", 2.0), ("f32(countTrailingZeros(i32(x[4])))", 32.0),
        ("f32(firstTrailingBit(i32(x[6])))", 2.0), ("f32(firstTrailingBit(i32(x[4])))", -1.0),
        ("f32(firstLeadingBit(vec2u(u32(x[6]), 0)).x)", 6.0), ("f32(firstLeadingBit(-i32(x[6])))", 6.0), ("f32(firstLeadingBit(i32(x[1])))", -1.0),
        ("f32(insertBits(u32(x[6]), 5, 1, u32(x[3])))", 106.0), ("f32(insertBits(-i32(x[6]), -1, u32(x[6]) - 60, 4))", -100.0),
        ("f32(insertBits(vec2i(i32(x[6])), vec2i(-1), 0, 32).y)", -1.0), ("f32(insertBits(i32(x[6]), 1, 3, 0))", 100.0),
    ];
    let stores: String = cases.iter().enumerate().map(|(i, (call, _))| format!("out[{i}] = {call};\n")).collect();
    let source = format!("@group(0) @binding(0) var<storage, read> x: array<f32>; @group(0) @binding(1) var<storage, read_write> out: array<f32>;
        @compute @workgroup_size(1) fn main() {{ let v = vec3f(x[0], x[1], x[2]); let m = mat2x3f(v, vec3f(x[3], x[4], x[5]));
        {stores} }}");
    let (shader, _) = dev.compile_wgsl_module(&source).expect("compile math module");
    let pipe = dev.create_compute_pipeline(GpuComputePipelineDesc { shader, entry_point: "main".into(), constants: Vec::new(), label: None })
        .expect("math pipeline");
    let src = buffer_with(&mut dev, 32, GpuBufferUsage::STORAGE, 0, &f32_bytes(&x));
    let bytes = cases.len() as u64 * 4;
    let dst = buffer_with(&mut dev, bytes, GpuBufferUsage::STORAGE.union(GpuBufferUsage::MAP_READ), 0, &vec![0; bytes as usize]);
    let storage = |binding, buffer, read_only| GpuResourceBinding::StorageBuffer { group: 0, binding, buffer, offset: 0, size: None, read_only };
    dev.submit(&[GpuCommand::ComputePass {
        label: None,
        commands: vec![
            GpuComputePassCmd::SetPipeline(pipe),
            GpuComputePassCmd::SetBindings(vec![storage(0, src, true), storage(1, dst, false)]),
            GpuComputePassCmd::DispatchWorkgroups { x: 1, y: 1, z: 1 },
        ],
    }]).expect("dispatch");
    let got = bytes_to_f32s(&dev.read_buffer(dst, 0, bytes).expect("read results"));
    let wrong: Vec<String> = cases.iter().zip(&got).filter(|((_, want), got)| (f64::from(**got) - want).abs() > want.abs() * 2e-6)
        .map(|((call, want), got)| format!("{call} = {got}, not {want}")).collect();
    assert!(wrong.is_empty(), "{}", wrong.join("\n"));
}

#[test]
fn vector_writes_by_index_land_in_their_lane() {
    let backend = HalGpuBackend::new();
    let mut dev = backend.create_hal_device("https://webgpu-lanes.example", Web3dApi::WebGpu).expect("live device");
    if !matches!(dev.hal_dialect(), hal_dialect::MSL | hal_dialect::SPIRV) { return; }
    // Lane `k` of each vector holds k + 1, plus 10 when it was written.
    let (mut vars, mut writes, mut want) = (String::new(), String::new(), Vec::new());
    for width in 2..=4usize {
        for (space, name) in [("function", "f"), ("private", "p"), ("workgroup", "w")] {
            for lane in 0..width {
                let v = format!("{name}{width}{lane}");
                let decl = format!("var<{space}> {v}: vec{width}f;\n");
                if space == "function" { writes += &decl } else { vars += &decl }
                writes += &format!("{v} = vec4f(1, 2, 3, 4).{}; {v}[at[{lane}]] += 10;\n", &"xyzw"[..width]);
                writes += &format!("for (var i = 0u; i < {width}; i++) {{ out[{} + i] = {v}[i]; }}\n", want.len());
                want.extend((0..width).map(|k| (k + 1 + if k == lane { 10 } else { 0 }) as f32));
            }
        }
    }
    let source = format!("@group(0) @binding(0) var<storage, read> at: array<u32>; @group(0) @binding(1) var<storage, read_write> out: array<f32>;
        {vars} @compute @workgroup_size(1) fn main() {{ {writes} }}");
    let (shader, _) = dev.compile_wgsl_module(&source).expect("compile lane module");
    let pipe = dev.create_compute_pipeline(GpuComputePipelineDesc { shader, entry_point: "main".into(), constants: Vec::new(), label: None })
        .expect("lane pipeline");
    let at: Vec<u8> = (0..4u32).flat_map(u32::to_le_bytes).collect();
    let src = buffer_with(&mut dev, 16, GpuBufferUsage::STORAGE, 0, &at);
    let bytes = want.len() as u64 * 4;
    let dst = buffer_with(&mut dev, bytes, GpuBufferUsage::STORAGE.union(GpuBufferUsage::MAP_READ), 0, &vec![0; bytes as usize]);
    let storage = |binding, buffer, read_only| GpuResourceBinding::StorageBuffer { group: 0, binding, buffer, offset: 0, size: None, read_only };
    dev.submit(&[GpuCommand::ComputePass {
        label: None,
        commands: vec![
            GpuComputePassCmd::SetPipeline(pipe),
            GpuComputePassCmd::SetBindings(vec![storage(0, src, true), storage(1, dst, false)]),
            GpuComputePassCmd::DispatchWorkgroups { x: 1, y: 1, z: 1 },
        ],
    }]).expect("dispatch");
    assert_eq!(bytes_to_f32s(&dev.read_buffer(dst, 0, bytes).expect("read results")), want);
}
