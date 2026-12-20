#![forbid(unsafe_code)]

//! Regressions for the WebGPU CTS wave-1 audit of `makepad-web-gpu-core`. Each test runs on the
//! headless device and, on a Metal device, live (pixels and buffer contents only there):
//! - `texture_sizes_and_copy_layouts_are_validated`: `createTexture` limits per dimension, the
//!   linear layout of `copyTextureToBuffer` (pitch, required pitches, span overflow), aspects,
//!   zero-extent no-ops, a 3D texture's slices copied out by depth, and texture-to-texture copies
//!   checked (levels, boxes, a volume into itself) before either side is touched.
//! - `draws_start_shader_indices_at_first_vertex_and_instance`: `@builtin(vertex_index)` and
//!   `@builtin(instance_index)` start at `firstVertex` / `firstInstance` with vertex and instance
//!   streams; vertex and index data a GPU copy wrote reach the draw; an indirect draw with a
//!   nonzero `firstInstance` draws nothing; a vertex input with no attribute is rejected.
//! - `written_depth_ends_inside_the_viewports_range`: `frag_depth` is clamped, clipping or not.
//! - `external_textures_load_and_sample_inside_their_edges`: `texture_external` in a shader.
//! - `a_pipelines_sample_mask_limits_what_its_draws_write`: `multisample.mask` and the shader's own
//!   `sample_mask` with one sample.
//! - `render_storage_views_merge_their_writes`: a render pass writing one buffer in place and
//!   through an overlapping view keeps both writes.
//! - `discarded_depth_reads_as_cleared_per_aspect`: a depth store op of `discard` leaves depth
//!   at 0.0 for the next load, while discarding only stencil keeps the stored depth.

use std::collections::HashSet;

use makepad_hal::types::{dialect as hal_dialect, Id as HalId};
use makepad_web_gpu_core::bind_state::{merge_view_writes, plan_copy_backs, CopyBack};
use makepad_web_gpu_core::texture_copy::linear_layout;
use makepad_web_gpu_core::{HalGpuBackend, HalGpuDevice};
use makepad_web_types::{
    GpuAddressMode, GpuBufferDesc, GpuBufferId, GpuBufferUsage, GpuColorAttachment, GpuColorTargetState, GpuCompareFunction,
    GpuCullMode, GpuDepthStencilAttachment, GpuDepthStencilState, GpuDevice, GpuError, GpuFilterMode, GpuFrontFace, GpuIndexFormat,
    GpuLoadOp, GpuPrimitiveTopology, GpuRenderPassCmd, GpuRenderPipelineDesc, GpuRenderPipelineId, GpuRenderTarget,
    GpuResourceBinding, GpuSamplerDesc, GpuStoreOp, GpuTexDataLayout, GpuTextureAspect, GpuTextureCopyEndpoint, GpuTextureCopyOp,
    GpuTextureDesc, GpuTextureDimension, GpuTextureFormat, GpuTextureId, GpuTextureUsage, GpuTextureViewDimension, GpuTextureWriteDst,
    GpuVertexAttribute, GpuVertexBufferLayout, GpuVertexFormat, GpuVertexStepMode, GpuCommand, ReadbackTarget, Web3dApi,
};

fn words(bytes: &[u8]) -> Vec<u32> {
    bytes.chunks_exact(4).map(|c| u32::from_le_bytes([c[0], c[1], c[2], c[3]])).collect()
}

/// [`devices`], and a Vulkan device live as well.
fn every_device(origin: &str) -> Vec<(bool, HalGpuDevice)> {
    let mut out = devices(origin);
    let gpu = HalGpuBackend::new().create_hal_device(origin, Web3dApi::WebGpu).expect("live device");
    if gpu.hal_dialect() == hal_dialect::SPIRV && !gpu.is_headless() { out.push((true, gpu)); }
    out
}

fn devices(origin: &str) -> Vec<(bool, HalGpuDevice)> {
    let mut out = vec![(false, HalGpuBackend::new_headless().create_hal_device(origin, Web3dApi::WebGpu).expect("headless device"))];
    let live = HalGpuBackend::new().create_hal_device(origin, Web3dApi::WebGpu).expect("live device");
    if live.hal_dialect() == hal_dialect::MSL {
        out.push((true, live));
    }
    out
}

fn buffer(dev: &mut HalGpuDevice, usage: GpuBufferUsage, bytes: &[u8]) -> GpuBufferId {
    let id = dev.create_buffer(GpuBufferDesc { size: bytes.len() as u64, usage, label: None }).expect("create buffer");
    dev.write_buffer(id, 0, bytes).expect("write buffer");
    id
}

fn u32_bytes(w: &[u32]) -> Vec<u8> {
    w.iter().flat_map(|w| w.to_le_bytes()).collect()
}

fn invalid<T: std::fmt::Debug>(r: Result<T, GpuError>, what: &str) -> String {
    match r {
        Err(GpuError::Validation(m)) => m,
        other => panic!("{what}: expected a validation error, got {other:?}"),
    }
}

fn pipeline(
    dev: &mut HalGpuDevice,
    src: &str,
    fragment_entry: &str,
    vertex_buffers: Vec<GpuVertexBufferLayout>,
    depth_stencil: Option<GpuDepthStencilState>,
) -> Result<GpuRenderPipelineId, GpuError> {
    let desc = pipeline_desc(dev, src, fragment_entry, vertex_buffers, depth_stencil)?;
    dev.create_render_pipeline(desc)
}

fn pipeline_desc(
    dev: &mut HalGpuDevice,
    src: &str,
    fragment_entry: &str,
    vertex_buffers: Vec<GpuVertexBufferLayout>,
    depth_stencil: Option<GpuDepthStencilState>,
) -> Result<GpuRenderPipelineDesc, GpuError> {
    let (shader, _) = dev.compile_wgsl_module(src)?;
    Ok(GpuRenderPipelineDesc {
        shader,
        fragment_shader: None,
        vertex_entry: "vs".into(),
        fragment_entry: Some(fragment_entry.into()),
        vertex_constants: Vec::new(),
        fragment_constants: Vec::new(),
        vertex_buffers,
        topology: GpuPrimitiveTopology::TriangleList,
        strip_index_format: None,
        front_face: GpuFrontFace::Ccw,
        cull_mode: GpuCullMode::None,
        unclipped_depth: false,
        depth_stencil,
        color_targets: vec![Some(GpuColorTargetState { format: GpuTextureFormat::Rgba8Unorm, ..GpuColorTargetState::default() })],
        sample_count: 1,
        sample_mask: u32::MAX,
        alpha_to_coverage: false,
        is_webgl: false,
        depth_slots: 0,
        label: None,
    })
}

/// Runs `commands` in a pass over a fresh cleared 1x1 target and returns its pixel (live only).
fn draw_pixel(
    dev: &mut HalGpuDevice,
    live: bool,
    depth: Option<GpuDepthStencilAttachment>,
    commands: Vec<GpuRenderPassCmd>,
) -> Option<Vec<u8>> {
    let usage = GpuTextureUsage::RENDER_ATTACHMENT.union(GpuTextureUsage::COPY_SRC);
    let tex = dev
        .create_texture(GpuTextureDesc { width: 1, height: 1, format: GpuTextureFormat::Rgba8Unorm, usage, ..Default::default() })
        .expect("create target");
    dev.submit(&[GpuCommand::RenderPass {
        label: None,
        color_attachments: vec![GpuColorAttachment {
            view_format: None,
            target: GpuRenderTarget::Texture { texture: tex, mip_level: 0, array_layer: 0 },
            resolve_target: None,
            load_op: GpuLoadOp::Clear([0.0; 4]),
            store_op: GpuStoreOp::Store,
        }],
        depth_stencil_attachment: depth,
        commands,
    }])
    .expect("render pass");
    live.then(|| dev.readback_texture(ReadbackTarget::Texture { id: tex, mip_level: 0, array_layer: 0 }, [0, 0, 1, 1]).unwrap())
}

#[test]
fn texture_sizes_and_copy_layouts_are_validated() {
    let layout_err = |r| invalid(r, "linear layout");
    assert!(layout_err(linear_layout([4, 1, 1], 1, 4, Some(100), None)).contains("multiple of 256"));
    assert!(layout_err(linear_layout([4, 2, 1], 1, 4, None, None)).contains("bytesPerRow is required"));
    assert!(layout_err(linear_layout([4, 1, 2], 1, 4, Some(256), None)).contains("rowsPerImage is required"));
    assert!(layout_err(linear_layout([4, 2, 1], 1, 4, Some(256), Some(1))).contains("rowsPerImage 1"));
    let huge = linear_layout([1, u32::MAX, u32::MAX], 1, 16, Some(u32::MAX & !255), Some(u32::MAX));
    assert!(layout_err(huge).contains("overflows"), "a span past u64 is an error, not a wrap");
    let l = linear_layout([4, 2, 3], 1, 4, Some(256), Some(2)).expect("3 images of 2 rows");
    assert_eq!(l.span, 256 * 2 * 2 + 256 + 16, "full images and rows, then one row of texels");
    assert_eq!(linear_layout([8, 8, 1], 4, 8, Some(256), None).expect("BC-style blocks").span, 256 + 16, "rows of 4x4 blocks");

    for (live, mut dev) in devices("https://cts-w1-audit-copy.example") {
        let usage = GpuTextureUsage::COPY_SRC.union(GpuTextureUsage::COPY_DST).union(GpuTextureUsage::TEXTURE_BINDING);
        let tex = |dev: &mut HalGpuDevice, dimension, [width, height, depth_or_array_layers]: [u32; 3], mips, format| {
            dev.create_texture(GpuTextureDesc {
                width, height, depth_or_array_layers, mip_level_count: mips, dimension, format, usage, ..Default::default()
            })
        };
        let rgba = GpuTextureFormat::Rgba8Unorm;
        invalid(tex(&mut dev, GpuTextureDimension::D1, [4, 2, 1], 1, rgba), "a 1D texture is one row");
        invalid(tex(&mut dev, GpuTextureDimension::D1, [4, 1, 1], 2, rgba), "a 1D texture has one level");
        invalid(tex(&mut dev, GpuTextureDimension::D2, [4, 4, 257], 1, rgba), "2D layers over maxTextureArrayLayers");
        invalid(tex(&mut dev, GpuTextureDimension::D3, [4, 4, 2049], 1, rgba), "3D depth over maxTextureDimension3D");
        invalid(tex(&mut dev, GpuTextureDimension::D3, [2, 2, 8], 5, rgba), "a 2x2x8 volume has 4 levels");
        tex(&mut dev, GpuTextureDimension::D3, [2, 2, 8], 4, rgba).expect("a volume's levels halve its depth too");

        // A 2x2x3 volume whose texel (x, y, z) holds [x, y, z, 0xA0].
        let vol = tex(&mut dev, GpuTextureDimension::D3, [2, 2, 3], 1, rgba).expect("create volume");
        let data: Vec<u8> = (0..12u8).flat_map(|i| [i % 2, (i / 2) % 2, i / 4, 0xA0]).collect();
        let layout = GpuTexDataLayout {
            offset: 0, bytes_per_row: Some(8), rows_per_image: Some(2), width: 2, height: 2, depth_or_array_layers: 3,
            flip_y: false, premultiply_alpha: false,
        };
        let dst = GpuTextureWriteDst { texture: vol, mip_level: 0, origin: [0, 0, 0], aspect: GpuTextureAspect::All };
        dev.write_texture(dst, &data, layout).expect("write volume");
        let usage = GpuBufferUsage::COPY_SRC.union(GpuBufferUsage::COPY_DST).union(GpuBufferUsage::MAP_READ);
        let out = buffer(&mut dev, usage, &[0xEE; 1536]);
        let copy = |dev: &mut HalGpuDevice, texture: GpuTextureId, origin, aspect, offset, bytes_per_row, rows_per_image, extent| {
            dev.copy_texture(GpuTextureCopyOp {
                src: GpuTextureCopyEndpoint::Texture { texture, mip_level: 0, origin, aspect },
                dst: GpuTextureCopyEndpoint::Buffer { buffer: out, offset, bytes_per_row, rows_per_image },
                extent,
                linear_filter: false,
            })
        };
        let all = GpuTextureAspect::All;
        copy(&mut dev, vol, [0, 0, 0], all, 0, Some(256), Some(2), [2, 2, 3]).expect("copy every slice");
        let first = live.then(|| dev.read_buffer(out, 0, 1536).unwrap());
        copy(&mut dev, vol, [0, 0, 1], all, 1024, Some(256), None, [2, 2, 1]).expect("copy slice 1 alone");
        invalid(copy(&mut dev, vol, [0, 0, 0], all, 0, Some(100), Some(2), [2, 2, 1]), "bytesPerRow 100");
        invalid(copy(&mut dev, vol, [0, 0, 0], all, 0, None, None, [2, 2, 1]), "two rows need a bytesPerRow");
        invalid(copy(&mut dev, vol, [0, 0, 0], all, 0, Some(256), None, [2, 2, 2]), "two slices need a rowsPerImage");
        invalid(copy(&mut dev, vol, [0, 0, 2], all, 0, Some(256), Some(2), [2, 2, 2]), "slices past the depth");
        invalid(copy(&mut dev, vol, [0, 0, 0], all, 1024, Some(256), Some(2), [2, 2, 3]), "a span past the buffer's end");
        invalid(copy(&mut dev, vol, [0, 0, 0], GpuTextureAspect::StencilOnly, 0, Some(256), None, [1, 1, 1]), "a colour stencil aspect");
        copy(&mut dev, vol, [0, 0, 0], all, 0, Some(256), Some(2), [0, 2, 3]).expect("a zero-width copy is a no-op");
        let depth_usage = GpuTextureUsage::RENDER_ATTACHMENT.union(GpuTextureUsage::COPY_SRC);
        let ds = dev
            .create_texture(GpuTextureDesc { format: GpuTextureFormat::Depth24PlusStencil8, usage: depth_usage, ..Default::default() })
            .expect("create depth-stencil");
        invalid(copy(&mut dev, ds, [0, 0, 0], GpuTextureAspect::DepthOnly, 0, Some(256), None, [1, 1, 1]), "depth24plus depth");
        invalid(copy(&mut dev, ds, [0, 0, 0], all, 0, Some(256), None, [1, 1, 1]), "both aspects at once");
        let other = tex(&mut dev, GpuTextureDimension::D3, [2, 2, 3], 1, rgba).expect("create second volume");
        let to_texture = |dev: &mut HalGpuDevice, src_mip, src_origin, dst, dst_origin, extent| {
            dev.copy_texture(GpuTextureCopyOp {
                src: GpuTextureCopyEndpoint::Texture { texture: vol, mip_level: src_mip, origin: src_origin, aspect: all },
                dst: GpuTextureCopyEndpoint::Texture { texture: dst, mip_level: 0, origin: dst_origin, aspect: all },
                extent,
                linear_filter: false,
            })
        };
        invalid(to_texture(&mut dev, 1, [0, 0, 0], other, [0, 0, 0], [1, 1, 1]), "a level past the source's");
        invalid(to_texture(&mut dev, 0, [1, 0, 0], other, [0, 0, 0], [2, 1, 1]), "a box past the source level");
        invalid(to_texture(&mut dev, 0, [0, 0, 0], other, [0, 0, 2], [1, 1, 2]), "slices past the destination's depth");
        invalid(to_texture(&mut dev, 0, [0, 0, 0], vol, [0, 0, 1], [1, 1, 1]), "a volume copied into itself");
        to_texture(&mut dev, 0, [0, 0, 0], other, [0, 0, 0], [2, 2, 3]).expect("a whole volume copies");
        if let Some(got) = first {
            for z in 0..3usize {
                for y in 0..2usize {
                    let at = z * 512 + y * 256;
                    assert_eq!(&got[at..at + 8], &[0, y as u8, z as u8, 0xA0, 1, y as u8, z as u8, 0xA0], "slice {z} row {y}");
                    assert!(got[at + 8..at + 256].iter().all(|b| *b == 0xEE), "slice {z} row {y} padding is kept");
                }
            }
            let got = dev.read_buffer(out, 1024, 264).unwrap();
            assert_eq!(&got[..8], &[0, 0, 1, 0xA0, 1, 0, 1, 0xA0], "slice 1 by origin z: row 0");
            assert_eq!(&got[256..264], &[0, 1, 1, 0xA0, 1, 1, 1, 0xA0], "slice 1 by origin z: row 1");
        }
    }
}

/// The colour is `(vertex_index, instance_index, tag, 255)` of the provoking vertex, where the
/// tag is an instance-step attribute.
const INDICES: &str = r#"
struct V { @builtin(position) pos: vec4f, @location(0) @interpolate(flat) c: vec4u };
@vertex fn vs(@builtin(vertex_index) vi: u32, @builtin(instance_index) ii: u32, @location(0) p: vec2f, @location(1) tag: u32) -> V {
    return V(vec4f(p, 0.0, 1.0), vec4u(vi, ii, tag, 255u));
}
@fragment fn fs(v: V) -> @location(0) vec4f { return vec4f(v.c) / 255.0; }
"#;

#[test]
fn draws_start_shader_indices_at_first_vertex_and_instance() {
    for (live, mut dev) in every_device("https://cts-w1-audit-indices.example") {
        let attr = |format, shader_location| GpuVertexAttribute { format, offset: 0, shader_location };
        let layouts = vec![
            GpuVertexBufferLayout { array_stride: 8, step_mode: GpuVertexStepMode::Vertex, attributes: vec![attr(GpuVertexFormat::Float32x2, 0)] },
            GpuVertexBufferLayout {
                array_stride: 4, step_mode: GpuVertexStepMode::Instance { divisor: 1 }, attributes: vec![attr(GpuVertexFormat::Uint32, 1)],
            },
        ];
        let missing = pipeline(&mut dev, INDICES, "fs", layouts[..1].to_vec(), None);
        assert!(invalid(missing, "@location(1) without an attribute").contains("no vertex attribute"));
        let pipe = pipeline(&mut dev, INDICES, "fs", layouts, None).expect("create pipeline");

        // Vertices 3..6 cover the target; 0..3 are degenerate. The vertex and index buffers
        // start zeroed and take their data from a GPU copy out of a storage buffer, which leaves
        // their CPU shadows stale.
        let positions: Vec<f32> = vec![0.0, 0.0, 0.0, 0.0, 0.0, 0.0, -1.0, -1.0, 3.0, -1.0, -1.0, 3.0];
        let position_bytes: Vec<u8> = positions.iter().flat_map(|f| f.to_le_bytes()).collect();
        let staging = GpuBufferUsage::STORAGE.union(GpuBufferUsage::COPY_SRC).union(GpuBufferUsage::COPY_DST);
        let src = buffer(&mut dev, staging, &[position_bytes.clone(), vec![0, 0, 1, 0, 2, 0, 0, 0]].concat());
        let vertices = buffer(&mut dev, GpuBufferUsage::VERTEX.union(GpuBufferUsage::COPY_DST), &[0; 48]);
        let indices = buffer(&mut dev, GpuBufferUsage::INDEX.union(GpuBufferUsage::COPY_DST), &[0; 8]);
        dev.copy_buffer(src, 0, vertices, 0, 48).expect("copy vertices");
        dev.copy_buffer(src, 48, indices, 0, 8).expect("copy indices");
        let tags = buffer(&mut dev, GpuBufferUsage::VERTEX.union(GpuBufferUsage::COPY_DST), &u32_bytes(&[10, 20, 30]));
        let indirect_usage = GpuBufferUsage::INDIRECT.union(GpuBufferUsage::COPY_DST);
        let indirect = buffer(&mut dev, indirect_usage, &u32_bytes(&[
            3, 1, 3, 0, 3, 1, 3, 2, 3, 1, 0, 3, 1, 3, 1, 4, 0, 5, 1, 0, 3, 0,
        ]));

        let setup = || vec![
            GpuRenderPassCmd::SetPipeline(pipe),
            GpuRenderPassCmd::SetVertexBuffer { slot: 0, buffer: vertices, offset: 0, size: None },
            GpuRenderPassCmd::SetVertexBuffer { slot: 1, buffer: tags, offset: 0, size: None },
            GpuRenderPassCmd::SetIndexBuffer { buffer: indices, format: GpuIndexFormat::Uint16, offset: 0, size: None },
        ];
        let cases = [
            (GpuRenderPassCmd::Draw { vertex_count: 3, instance_count: 1, first_vertex: 3, first_instance: 2 }, [3u8, 2, 30, 255]),
            (GpuRenderPassCmd::DrawIndexed { index_count: 3, instance_count: 1, first_index: 0, base_vertex: 3, first_instance: 1 }, [3, 1, 20, 255]),
            (GpuRenderPassCmd::DrawIndirect { indirect_buffer: indirect, indirect_offset: 0, allow_first_instance: false }, [3, 0, 10, 255]),
            // `firstInstance` 2 without `indirect-first-instance`: a no-op.
            (GpuRenderPassCmd::DrawIndirect { indirect_buffer: indirect, indirect_offset: 16, allow_first_instance: false }, [0; 4]),
            (GpuRenderPassCmd::DrawIndexedIndirect { indirect_buffer: indirect, indirect_offset: 32, allow_first_instance: false }, [0; 4]),
            // The same bytes with the feature yield both the correct index and instance attribute.
            (GpuRenderPassCmd::DrawIndirect { indirect_buffer: indirect, indirect_offset: 16, allow_first_instance: true }, [3, 2, 30, 255]),
            (GpuRenderPassCmd::DrawIndexedIndirect { indirect_buffer: indirect, indirect_offset: 32, allow_first_instance: true }, [3, 1, 20, 255]),
            // Past the 6 vertices or 4 indices: no error (only the GPU knows), and nothing drawn.
            (GpuRenderPassCmd::DrawIndexed { index_count: 3, instance_count: 1, first_index: 0, base_vertex: 4, first_instance: 0 }, [0; 4]),
            (GpuRenderPassCmd::DrawIndirect { indirect_buffer: indirect, indirect_offset: 52, allow_first_instance: false }, [0; 4]),
            (GpuRenderPassCmd::DrawIndexedIndirect { indirect_buffer: indirect, indirect_offset: 68, allow_first_instance: false }, [0; 4]),
        ];
        for (draw, want) in cases {
            let mut commands = setup();
            commands.push(draw.clone());
            if let Some(px) = draw_pixel(&mut dev, live, None, commands) {
                assert_eq!(px, want, "{draw:?}: (vertex_index, instance_index, instance tag)");
            }
        }
    }
}

const MASKED: &str = r#"
@vertex fn vs(@builtin(vertex_index) vi: u32) -> @builtin(position) vec4f {
    return vec4f(f32(i32(vi & 1u) * 4 - 1), f32(i32(vi >> 1u) * 4 - 1), 0.0, 1.0);
}
@fragment fn fs() -> @location(0) vec4f { return vec4f(1.0); }
@fragment fn nothing() {}
struct Out { @location(0) color: vec4f, @builtin(sample_mask) mask: u32 }
@fragment fn own(@builtin(sample_index) index: u32, @builtin(sample_mask) covered: u32) -> Out {
    if (covered == 0u) { return Out(vec4f(0.0), 0u); }
    return Out(vec4f(f32(covered)), 1u << index);
}
@fragment fn blocked(@builtin(sample_mask) covered: u32) -> Out { return Out(vec4f(1.0), covered & 2u); }
"#;

#[test]
fn a_pipelines_sample_mask_limits_what_its_draws_write() {
    for (live, mut dev) in every_device("https://cts-w1-audit-mask.example") {
        for (entry, shown) in [("fs", 255), ("own", 255), ("blocked", 0)] {
            for (sample_mask, want) in [(0, 0), (2, 0), (1, shown), (u32::MAX, shown)] {
                let desc = pipeline_desc(&mut dev, MASKED, entry, Vec::new(), None).expect("compile");
                let pipe = dev.create_render_pipeline(GpuRenderPipelineDesc { sample_mask, ..desc }).expect("masked pipeline");
                let draw = GpuRenderPassCmd::Draw { vertex_count: 3, instance_count: 1, first_vertex: 0, first_instance: 0 };
                let pixel = draw_pixel(&mut dev, live, None, vec![GpuRenderPassCmd::SetPipeline(pipe), draw]);
                assert!(pixel.is_none_or(|p| p == [want; 4]), "{entry} with mask {sample_mask:#x}");
            }
        }
        // a stage without outputs, and none at all, still build with a mask
        for fragment_entry in [Some("nothing".to_string()), None] {
            let depth = GpuDepthStencilState { format: GpuTextureFormat::Depth32Float, depth_write_enabled: true, ..Default::default() };
            let desc = pipeline_desc(&mut dev, MASKED, "fs", Vec::new(), Some(depth)).expect("compile");
            dev.create_render_pipeline(GpuRenderPipelineDesc { sample_mask: 0, fragment_entry, color_targets: Vec::new(), ..desc }).expect("depth-only pipeline");
        }
    }
}

const EXTERNAL: &str = r#"
@group(0) @binding(0) var tex: texture_external;
@group(0) @binding(1) var smp: sampler;
@vertex fn vs(@builtin(vertex_index) vi: u32) -> @builtin(position) vec4f {
    return vec4f(f32(i32(vi & 1u) * 4 - 1), f32(i32(vi >> 1u) * 4 - 1), 0.0, 1.0);
}
@fragment fn fs() -> @location(0) vec4f {
    let first = textureLoad(tex, vec2u(0, 0)).r;
    let last = textureSampleBaseClampToEdge(tex, smp, vec2f(1.0, 0.5)).g;
    return vec4f(first, last, f32(textureDimensions(tex).x) / 2.0, 1.0);
}
"#;

#[test]
fn external_textures_load_and_sample_inside_their_edges() {
    for (live, mut dev) in every_device("https://cts-w1-audit-external.example") {
        let tex = dev.create_texture(GpuTextureDesc { width: 2, height: 1, format: GpuTextureFormat::Rgba8Unorm, ..Default::default() }).expect("create texture");
        let dst = GpuTextureWriteDst { texture: tex, mip_level: 0, origin: [0; 3], aspect: GpuTextureAspect::All };
        dev.write_texture(dst, &[255, 0, 0, 255, 0, 255, 0, 255], GpuTexDataLayout {
            offset: 0, bytes_per_row: Some(8), rows_per_image: Some(1), width: 2, height: 1, depth_or_array_layers: 1, flip_y: false, premultiply_alpha: false,
        }).expect("two texels");
        let pipe = pipeline(&mut dev, EXTERNAL, "fs", Vec::new(), None).expect("external texture pipeline");
        // A repeating, filtering sampler would mix both texels at the edge.
        let repeat = GpuAddressMode::Repeat;
        let sampler = GpuSamplerDesc { address_mode_u: repeat, address_mode_v: repeat, mag_filter: GpuFilterMode::Linear, min_filter: GpuFilterMode::Linear, ..Default::default() };
        let pixel = draw_pixel(&mut dev, live, None, vec![
            GpuRenderPassCmd::SetPipeline(pipe),
            GpuRenderPassCmd::SetBindings(vec![
                GpuResourceBinding::Texture { sampled_format: None, group: 0, binding: 0, texture: tex, base_mip: 0, mip_count: 1, base_layer: 0, layer_count: 1, dimension: GpuTextureViewDimension::D2 },
                GpuResourceBinding::Sampler { group: 0, binding: 1, sampler },
            ]),
            GpuRenderPassCmd::Draw { vertex_count: 3, instance_count: 1, first_vertex: 0, first_instance: 0 },
        ]);
        assert!(pixel.is_none_or(|p| p == [255; 4]), "the first texel's red, the last one's green and the width");
    }
}

const STORAGE_WRITES: &str = r#"
@group(0) @binding(0) var<storage, read_write> o: array<u32>;
@vertex fn vs(@builtin(vertex_index) vi: u32) -> @builtin(position) vec4f {
    return vec4f(f32(i32(vi & 1u) * 4 - 1), f32(i32(vi >> 1u) * 4 - 1), 0.0, 1.0);
}
@fragment fn whole() -> @location(0) vec4f { o[64] = 1u; return vec4f(1.0); }
@fragment fn tail() -> @location(0) vec4f { o[1] = 2u; return vec4f(1.0); }
"#;

#[test]
fn render_storage_views_merge_their_writes() {
    let id = |i| HalId::new(i, 1);
    let back = |view, dst, offset, len| CopyBack { view: id(view), dst: id(dst), offset, len };
    let (plain, merged) = plan_copy_backs(vec![back(1, 9, 0, 16), back(2, 8, 0, 8), back(3, 9, 8, 16)], &HashSet::new());
    assert_eq!(plain.iter().map(|c| c.view).collect::<Vec<_>>(), [id(2)], "a lone view copies back plainly");
    assert_eq!(merged.len(), 1, "overlapping views of one buffer merge");
    let (dst, offset, len, views) = &merged[0];
    assert_eq!((*dst, *offset, *len, views.len()), (id(9), 0, 24, 2), "the merge covers both views");
    let (plain, merged) = plan_copy_backs(vec![back(1, 9, 0, 8)], &HashSet::from([id(9)]));
    assert!(plain.is_empty() && merged.len() == 1, "a view of a buffer also written in place merges");
    let merged = merge_view_writes(&[0; 8], vec![0, 0, 9, 0, 0, 0, 0, 0], &[(0, vec![1, 0, 0, 0]), (4, vec![0, 0, 0, 5])]);
    assert_eq!(merged, [1, 0, 9, 0, 0, 0, 0, 5], "each view's changed bytes over the in-place write");

    for (live, mut dev) in every_device("https://cts-w1-audit-merge.example") {
        let whole = pipeline(&mut dev, STORAGE_WRITES, "whole", Vec::new(), None).expect("pipeline writing o[64]");
        let tail = pipeline(&mut dev, STORAGE_WRITES, "tail", Vec::new(), None).expect("pipeline writing o[1]");
        let usage = GpuBufferUsage::STORAGE.union(GpuBufferUsage::COPY_SRC).union(GpuBufferUsage::COPY_DST);
        let out = buffer(&mut dev, usage, &[0; 512]);
        let bind = |offset, size| vec![GpuResourceBinding::StorageBuffer { group: 0, binding: 0, buffer: out, offset, size, read_only: false }];
        let draw = GpuRenderPassCmd::Draw { vertex_count: 3, instance_count: 1, first_vertex: 0, first_instance: 0 };
        // Nonzero vertex and instance counts alone do not imply any fragment ran.
        draw_pixel(&mut dev, live, None, vec![
            GpuRenderPassCmd::SetPipeline(whole),
            GpuRenderPassCmd::SetBindings(bind(0, Some(256))),
            draw.clone(), // Word 64 is outside this view, even though the buffer is longer.
            GpuRenderPassCmd::SetBindings(bind(0, None)),
            GpuRenderPassCmd::Draw { vertex_count: 2, instance_count: 1, first_vertex: 0, first_instance: 0 },
        ]);
        if live {
            assert_eq!(words(&dev.read_buffer(out, 256, 8).unwrap()), [0, 0], "no complete primitive, no store");
        }
        // The whole buffer binds in place (word 64); bytes 256.. bind through a view, whose word 1
        // is the buffer's word 65.
        draw_pixel(&mut dev, live, None, vec![
            GpuRenderPassCmd::SetPipeline(whole),
            GpuRenderPassCmd::SetBindings(bind(0, None)),
            draw.clone(),
            GpuRenderPassCmd::SetPipeline(tail),
            GpuRenderPassCmd::SetBindings(bind(256, Some(256))),
            draw,
        ]);
        if live {
            assert_eq!(words(&dev.read_buffer(out, 256, 8).unwrap()), [1, 2], "the in-place write and the view's write both survive");
        }
    }
}

const DEPTH_TEST: &str = r#"
@vertex fn vs(@builtin(vertex_index) vi: u32) -> @builtin(position) vec4f {
    return vec4f(f32(i32(vi & 1u) * 4 - 1), f32(i32(vi >> 1u) * 4 - 1), 0.1, 1.0);
}
@fragment fn fs() -> @location(0) vec4f { return vec4f(1.0, 0.0, 0.0, 1.0); }
"#;

#[test]
fn multisampled_depth_copies_survive_source_changes() {
    for (live, mut dev) in every_device("https://depth-copy.example") {
        let format = GpuTextureFormat::Depth32Float;
        let state = |depth_compare| Some(GpuDepthStencilState {
            format, depth_compare, depth_write_enabled: true, ..Default::default()
        });
        let mut desc = pipeline_desc(&mut dev, DEPTH_TEST, "fs", Vec::new(), state(GpuCompareFunction::Equal)).unwrap();
        desc.sample_count = 4;
        let verify = dev.create_render_pipeline(desc.clone()).unwrap();
        desc.depth_stencil = state(GpuCompareFunction::Always);
        desc.fragment_entry = None;
        desc.color_targets.clear();
        let write = dev.create_render_pipeline(desc).unwrap();
        let mut texture = |format, sample_count| dev.create_texture(GpuTextureDesc {
            format, sample_count, usage: GpuTextureUsage::RENDER_ATTACHMENT.union(GpuTextureUsage::COPY_SRC).union(GpuTextureUsage::COPY_DST),
            ..Default::default()
        }).unwrap();
        let (src, mid, dst) = (texture(format, 4), texture(format, 4), texture(format, 4));
        let (ms, result) = (texture(GpuTextureFormat::Rgba8Unorm, 4), texture(GpuTextureFormat::Rgba8Unorm, 1));
        let target = |texture| GpuRenderTarget::Texture { texture, mip_level: 0, array_layer: 0 };
        let pass = |id, op, color_attachments, commands| GpuCommand::RenderPass {
            label: None, color_attachments, commands,
            depth_stencil_attachment: Some(GpuDepthStencilAttachment {
                target: target(id), depth_load_op: Some(op), depth_store_op: Some(GpuStoreOp::Store), depth_read_only: false,
                stencil_load_op: None, stencil_store_op: None, stencil_read_only: false,
            }),
        };
        let endpoint = |texture| GpuTextureCopyEndpoint::Texture { texture, mip_level: 0, origin: [0; 3], aspect: GpuTextureAspect::All };
        let copy = |a, b| GpuCommand::CopyTexture(GpuTextureCopyOp {
            src: endpoint(a), dst: endpoint(b), extent: [1; 3], linear_filter: false,
        });
        let draw = |pipe| vec![GpuRenderPassCmd::SetPipeline(pipe),
            GpuRenderPassCmd::Draw { vertex_count: 3, instance_count: 1, first_vertex: 0, first_instance: 0 }];
        dev.submit(&[pass(src, GpuLoadOp::Clear(0.0), vec![], draw(write)), copy(src, mid)]).unwrap();
        dev.submit(&[
            pass(src, GpuLoadOp::Clear(1.0), vec![], vec![]), copy(mid, dst),
            pass(mid, GpuLoadOp::Clear(0.0), vec![], vec![]),
            pass(dst, GpuLoadOp::Load, vec![GpuColorAttachment {
                view_format: None, target: target(ms), resolve_target: Some(target(result)),
                load_op: GpuLoadOp::Clear([0.0; 4]), store_op: GpuStoreOp::Discard,
            }], draw(verify)),
        ]).unwrap();
        if live {
            let pixel = dev.readback_texture(ReadbackTarget::Texture { id: result, mip_level: 0, array_layer: 0 }, [0, 0, 1, 1]).unwrap();
            assert_eq!(pixel, [255, 0, 0, 255]);
        }
    }
}

#[test]
fn discarded_depth_reads_as_cleared_per_aspect() {
    for (live, mut dev) in devices("https://cts-w1-audit-discard.example") {
        let format = GpuTextureFormat::Depth24PlusStencil8;
        let state = GpuDepthStencilState { format, depth_compare: GpuCompareFunction::Less, ..GpuDepthStencilState::default() };
        let pipe = pipeline(&mut dev, DEPTH_TEST, "fs", Vec::new(), Some(state)).expect("depth-tested pipeline");
        // Depth 0.25 stored keeps the draw at 0.1 (red); discarded, depth reads 0.0 and fails it.
        for (depth_store, stencil_store, want) in [
            (GpuStoreOp::Store, GpuStoreOp::Discard, [255u8, 0, 0, 255]),
            (GpuStoreOp::Discard, GpuStoreOp::Store, [0, 0, 0, 0]),
        ] {
            let ds = dev
                .create_texture(GpuTextureDesc { format, usage: GpuTextureUsage::RENDER_ATTACHMENT, ..Default::default() })
                .expect("create depth-stencil");
            let attachment = |depth_load_op, depth_store_op, stencil_load_op, stencil_store_op| GpuDepthStencilAttachment {
                target: GpuRenderTarget::Texture { texture: ds, mip_level: 0, array_layer: 0 },
                depth_load_op: Some(depth_load_op),
                depth_store_op: Some(depth_store_op),
                depth_read_only: false,
                stencil_load_op: Some(stencil_load_op),
                stencil_store_op: Some(stencil_store_op),
                stencil_read_only: false,
            };
            let clear = attachment(GpuLoadOp::Clear(0.25), depth_store, GpuLoadOp::Clear(7), stencil_store);
            draw_pixel(&mut dev, live, Some(clear), Vec::new());
            let load = attachment(GpuLoadOp::Load, GpuStoreOp::Store, GpuLoadOp::Load, GpuStoreOp::Store);
            let draw = GpuRenderPassCmd::Draw { vertex_count: 3, instance_count: 1, first_vertex: 0, first_instance: 0 };
            let px = draw_pixel(&mut dev, live, Some(load), vec![GpuRenderPassCmd::SetPipeline(pipe), draw]);
            if let Some(px) = px {
                assert_eq!(px, want, "depth {depth_store:?}, stencil {stencil_store:?}");
            }
        }
    }
}

const WRITTEN_DEPTH: &str = r#"
@vertex fn vs(@builtin(vertex_index) vi: u32) -> @builtin(position) vec4f {
    return vec4f(f32(i32(vi & 1u) * 4 - 1), f32(i32(vi >> 1u) * 4 - 1), 0.5, 1.0);
}
struct Deep { @builtin(frag_depth) depth: f32, @location(0) color: vec4f };
@fragment fn deep() -> Deep { return Deep(1.0, vec4f(0.0, 1.0, 0.0, 1.0)); }
@fragment fn fs() -> @location(0) vec4f { return vec4f(1.0, 0.0, 0.0, 1.0); }
"#;

#[test]
fn written_depth_ends_inside_the_viewports_range() {
    for (live, mut dev) in every_device("https://cts-w1-audit-depth-range.example") {
        let format = GpuTextureFormat::Depth32Float;
        let state = |depth_compare| Some(GpuDepthStencilState { format, depth_compare, depth_write_enabled: true, ..Default::default() });
        let deep = pipeline(&mut dev, WRITTEN_DEPTH, "deep", Vec::new(), state(GpuCompareFunction::Always)).expect("depth-writing pipeline");
        let nearer = pipeline(&mut dev, WRITTEN_DEPTH, "fs", Vec::new(), state(GpuCompareFunction::Less)).expect("depth-tested pipeline");
        let ds = dev.create_texture(GpuTextureDesc { format, usage: GpuTextureUsage::RENDER_ATTACHMENT, ..Default::default() }).expect("create depth");
        let depth = GpuDepthStencilAttachment {
            target: GpuRenderTarget::Texture { texture: ds, mip_level: 0, array_layer: 0 },
            depth_load_op: Some(GpuLoadOp::Clear(0.0)), depth_store_op: Some(GpuStoreOp::Store), depth_read_only: false,
            stencil_load_op: None, stencil_store_op: None, stencil_read_only: false,
        };
        let viewport = |max_depth| GpuRenderPassCmd::SetViewport { x: 0.0, y: 0.0, width: 1.0, height: 1.0, min_depth: 0.0, max_depth };
        let draw = GpuRenderPassCmd::Draw { vertex_count: 3, instance_count: 1, first_vertex: 0, first_instance: 0 };
        let pixel = draw_pixel(&mut dev, live, Some(depth), vec![
            GpuRenderPassCmd::SetPipeline(deep), viewport(0.25), draw.clone(),
            GpuRenderPassCmd::SetPipeline(nearer), viewport(1.0), draw, // at 0.5, behind 0.25 and before 1.0
        ]);
        assert!(pixel.is_none_or(|p| p == [0, 255, 0, 255]), "the written 1.0 is stored as 0.25");
    }
}

#[test]
fn compute_volume_load_uses_the_bound_mip_and_slice() {
    use makepad_web_types::{GpuComputePassCmd, GpuComputePipelineDesc};

    let mut dev = HalGpuBackend::new().create_hal_device("https://volume-load.example", Web3dApi::WebGpu).unwrap();
    if dev.hal_dialect() != hal_dialect::SPIRV || dev.is_headless() { return; }
    for (format, texel, full) in [(GpuTextureFormat::Rgba8Unorm, "f32", 1.0f32.to_bits()), (GpuTextureFormat::Rgba8Uint, "u32", 255)] {
        let tex = dev.create_texture(GpuTextureDesc {
            width: 2, height: 2, depth_or_array_layers: 4, mip_level_count: 2,
            dimension: GpuTextureDimension::D3, format, ..Default::default()
        }).unwrap();
        dev.write_texture(GpuTextureWriteDst { texture: tex, mip_level: 1, origin: [0; 3], aspect: GpuTextureAspect::All },
            &[255, 0, 0, 255, 0, 255, 0, 255], GpuTexDataLayout {
                offset: 0, bytes_per_row: Some(4), rows_per_image: Some(1), width: 1, height: 1,
                depth_or_array_layers: 2, flip_y: false, premultiply_alpha: false,
            }).unwrap();
        let (shader, _) = dev.compile_wgsl_module(&r#"
            @group(0) @binding(0) var tex: texture_3d<T>;
            @group(0) @binding(1) var<storage, read_write> dst: array<vec4<T>>;
            @compute @workgroup_size(1) fn cs(@builtin(global_invocation_id) id: vec3u) {
                let size = textureDimensions(tex, 0);
                dst[id.z * size.x * size.y] = textureLoad(tex, id, 0);
            }
        "#.replace("T>", &format!("{texel}>"))).unwrap();
        let pipe = dev.create_compute_pipeline(GpuComputePipelineDesc {
            shader, entry_point: "cs".into(), constants: vec![], label: None,
        }).unwrap();
        let out = buffer(&mut dev, GpuBufferUsage::STORAGE.union(GpuBufferUsage::COPY_SRC).union(GpuBufferUsage::COPY_DST), &[0; 32]);
        dev.submit(&[GpuCommand::ComputePass { label: None, commands: vec![
            GpuComputePassCmd::SetPipeline(pipe),
            GpuComputePassCmd::SetBindings(vec![
                GpuResourceBinding::Texture { sampled_format: None, group: 0, binding: 0, texture: tex, base_mip: 1, mip_count: 1,
                    base_layer: 0, layer_count: 1, dimension: GpuTextureViewDimension::D3 },
                GpuResourceBinding::StorageBuffer { group: 0, binding: 1, buffer: out, offset: 0, size: None, read_only: false },
            ]),
            GpuComputePassCmd::DispatchWorkgroups { x: 1, y: 1, z: 2 },
        ]}]).unwrap();
        assert_eq!(words(&dev.read_buffer(out, 0, 32).unwrap()), [full, 0, 0, full, 0, full, 0, full]);
    }
}
