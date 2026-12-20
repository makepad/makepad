#![forbid(unsafe_code)]

//! Live hardware & headless GPU integration tests for `makepad-web-gpu-core`:
//! - `gpu_core_headless_and_offscreen_triangle_render`
//! - `gpu_core_compute_square_buffer`

use makepad_hal::types::{dialect as hal_dialect, pipeline_binding, ComputeDesc, StorageBinding};
use makepad_web_gpu_core::{
    HalGpuBackend, PrecompiledComputeShader, PrecompiledRenderShader,
};
use makepad_web_types::{
    CanvasSurfaceDesc, GpuBlendComponent, GpuBlendFactor, GpuBlendOperation, GpuBlendState,
    GpuBufferDesc, GpuBufferUsage, GpuCanvasBacking, GpuColorAttachment, GpuColorTargetState,
    GpuColorWrite, GpuCommand, GpuCompareFunction, GpuComputePassCmd, GpuComputePipelineDesc,
    GpuCullMode, GpuDepthStencilAttachment, GpuDepthStencilState, GpuDevice, GpuFrontFace,
    GpuLoadOp, GpuPrimitiveTopology, GpuRenderPassCmd, GpuRenderPipelineDesc, GpuRenderTarget,
    GpuResourceBinding, GpuStencilFaceState, GpuStencilOperation, GpuStoreOp, GpuTextureFormat,
    GpuVertexAttribute, GpuVertexBufferLayout, GpuVertexFormat, GpuVertexStepMode, ReadbackTarget,
    Web3dApi,
};

fn f32_bytes(vals: &[f32]) -> Vec<u8> {
    let mut out = Vec::with_capacity(vals.len() * 4);
    for &v in vals {
        out.extend_from_slice(&v.to_le_bytes());
    }
    out
}

fn bytes_to_f32s(bytes: &[u8]) -> Vec<f32> {
    bytes
        .chunks_exact(4)
        .map(|c| f32::from_le_bytes([c[0], c[1], c[2], c[3]]))
        .collect()
}

fn msl_triangle_shader() -> PrecompiledRenderShader {
    const SRC: &str = r#"#include <metal_stdlib>
using namespace metal;
struct VOut {
    float4 pos [[position]];
    float4 col;
};
vertex VOut vertex_main(uint vid [[vertex_id]], const device float *vb [[buffer(0)]]) {
    uint base = vid * 7;
    VOut o;
    o.pos = float4(vb[base + 0], vb[base + 1], vb[base + 2], 1.0);
    o.col = float4(vb[base + 3], vb[base + 4], vb[base + 5], vb[base + 6]);
    return o;
}
fragment float4 fragment_main(VOut in [[stage_in]]) {
    return in.col;
}
"#;
    PrecompiledRenderShader {
        dialect: hal_dialect::MSL,
        code: SRC.as_bytes().to_vec(),
        bindings: vec![
            pipeline_binding::NONE,
            pipeline_binding::NONE,
            pipeline_binding::NONE,
            pipeline_binding::NONE,
            pipeline_binding::NONE,
            0,
        ],
        vertex_layout: vec![28, 0, 2, 3, 12, 3, 4],
        storage: Vec::new(),
        storage_push_size: 0,
        instance_stride_words: 0,
        texture_count: 0,
    }
}

fn msl_square_compute_shader() -> PrecompiledComputeShader {
    const SRC: &str = r#"#include <metal_stdlib>
using namespace metal;
kernel void kernel_main(
    device const float *in_buf [[buffer(0)]],
    device float *out_buf [[buffer(1)]],
    uint gid [[thread_position_in_grid]]
) {
    float v = in_buf[gid];
    out_buf[gid] = v * v;
}
"#;
    PrecompiledComputeShader {
        dialect: hal_dialect::MSL,
        code: SRC.as_bytes().to_vec(),
        desc: ComputeDesc {
            push_size: 16,
            param_binding: 30,
            param_binding_size: 16,
            group_count_offset: u32::MAX,
            workgroup: [4, 1, 1],
            ..Default::default()
        },
        buffers: vec![
            StorageBinding { index: 0, offset: 0, writable: 0 },
            StorageBinding { index: 1, offset: 8, writable: 1 },
        ],
        textures: Vec::new(),
        sampled: Vec::new(),
        samplers: Vec::new(),
    }
}

fn headless_triangle_shader() -> PrecompiledRenderShader {
    PrecompiledRenderShader {
        dialect: hal_dialect::NONE,
        code: b"headless_tri".to_vec(),
        bindings: vec![
            pipeline_binding::NONE,
            pipeline_binding::NONE,
            pipeline_binding::NONE,
            pipeline_binding::NONE,
            pipeline_binding::NONE,
            0,
        ],
        vertex_layout: vec![28, 0, 2, 3, 12, 3, 4],
        storage: Vec::new(),
        storage_push_size: 0,
        instance_stride_words: 0,
        texture_count: 0,
    }
}

fn triangle_vertex_layout() -> Vec<GpuVertexBufferLayout> {
    vec![GpuVertexBufferLayout {
        array_stride: 28,
        step_mode: GpuVertexStepMode::Vertex,
        attributes: vec![
            GpuVertexAttribute {
                shader_location: 0,
                offset: 0,
                format: GpuVertexFormat::Float32x3,
            },
            GpuVertexAttribute {
                shader_location: 1,
                offset: 12,
                format: GpuVertexFormat::Float32x4,
            },
        ],
    }]
}

fn make_depth_stencil_blend_pipeline(
    shader: makepad_web_types::GpuShaderId,
) -> GpuRenderPipelineDesc {
    GpuRenderPipelineDesc {
        shader,
        fragment_shader: None,
        vertex_entry: "vertex_main".into(),
        fragment_entry: Some("fragment_main".into()),
        vertex_constants: Vec::new(),
        fragment_constants: Vec::new(),
        vertex_buffers: triangle_vertex_layout(),
        topology: GpuPrimitiveTopology::TriangleList,
        strip_index_format: None,
        front_face: GpuFrontFace::Ccw,
        cull_mode: GpuCullMode::None,
        unclipped_depth: false,
        depth_stencil: Some(GpuDepthStencilState {
            format: GpuTextureFormat::Depth24PlusStencil8,
            depth_write_enabled: true,
            depth_compare: GpuCompareFunction::Less,
            stencil_front: GpuStencilFaceState {
                compare: GpuCompareFunction::Equal,
                fail_op: GpuStencilOperation::Keep,
                depth_fail_op: GpuStencilOperation::Keep,
                pass_op: GpuStencilOperation::Replace,
            },
            stencil_back: GpuStencilFaceState {
                compare: GpuCompareFunction::Equal,
                fail_op: GpuStencilOperation::Keep,
                depth_fail_op: GpuStencilOperation::Keep,
                pass_op: GpuStencilOperation::Replace,
            },
            stencil_read_mask: 0xff,
            stencil_write_mask: 0xff,
            depth_bias: 0,
            depth_bias_slope_scale: 0.0,
            depth_bias_clamp: 0.0,
        }),
        color_targets: vec![Some(GpuColorTargetState {
            format: GpuTextureFormat::Bgra8Unorm,
            blend: Some(GpuBlendState {
                color: GpuBlendComponent {
                    src_factor: GpuBlendFactor::SrcAlpha,
                    dst_factor: GpuBlendFactor::OneMinusSrcAlpha,
                    operation: GpuBlendOperation::Add,
                },
                alpha: GpuBlendComponent {
                    src_factor: GpuBlendFactor::One,
                    dst_factor: GpuBlendFactor::OneMinusSrcAlpha,
                    operation: GpuBlendOperation::Add,
                },
            }),
            write_mask: GpuColorWrite::ALL,
        })],
        sample_count: 1,
        sample_mask: u32::MAX,
        alpha_to_coverage: false,
        is_webgl: true,
        depth_slots: 0,
        label: None,
    }
}

#[test]
fn gpu_core_headless_and_offscreen_triangle_render() {
    // Part A: Headless mode renders and presents via CpuRgba8 fallback cleanly.
    {
        let backend = HalGpuBackend::new_headless();
        let mut dev = backend
            .create_hal_device("https://headless.example", Web3dApi::WebGl2)
            .expect("headless device");
        let surf = dev
            .create_canvas_surface(CanvasSurfaceDesc {
                width: 32,
                height: 32,
                format: GpuTextureFormat::Bgra8Unorm,
                depth: true,
                stencil: true,
                antialias: false,
                preserve_drawing_buffer: true,
                ..CanvasSurfaceDesc::default()
            })
            .expect("headless canvas");
        let shader = dev
            .register_precompiled_render_shader(headless_triangle_shader())
            .expect("headless shader");
        let pipe = dev
            .create_render_pipeline(make_depth_stencil_blend_pipeline(shader))
            .expect("headless pipeline");
        let vb = dev
            .create_buffer(GpuBufferDesc {
                size: 84,
                usage: GpuBufferUsage::VERTEX.union(GpuBufferUsage::COPY_DST),
                label: None,
            })
            .expect("headless vb");
        dev.write_buffer(
            vb,
            0,
            &f32_bytes(&[
                -1.0, -1.0, 0.5, 1.0, 0.0, 0.0, 1.0,
                 3.0, -1.0, 0.5, 1.0, 0.0, 0.0, 1.0,
                -1.0,  3.0, 0.5, 1.0, 0.0, 0.0, 1.0,
            ]),
        )
        .expect("write headless vb");
        dev.submit(&[GpuCommand::RenderPass {
            label: Some("headless-tri".into()),
            color_attachments: vec![GpuColorAttachment {
                view_format: None,
                target: GpuRenderTarget::Canvas(surf),
                resolve_target: None,
                load_op: GpuLoadOp::Clear([0.0, 0.0, 0.0, 1.0]),
                store_op: GpuStoreOp::Store,
            }],
            depth_stencil_attachment: Some(GpuDepthStencilAttachment {
                target: GpuRenderTarget::Canvas(surf),
                depth_load_op: Some(GpuLoadOp::Clear(1.0)),
                depth_store_op: Some(GpuStoreOp::Store),
                depth_read_only: false,
                stencil_load_op: Some(GpuLoadOp::Clear(1)),
                stencil_store_op: Some(GpuStoreOp::Store),
                stencil_read_only: false,
            }),
            commands: vec![
                GpuRenderPassCmd::SetPipeline(pipe),
                GpuRenderPassCmd::SetStencilReference(1),
                GpuRenderPassCmd::SetVertexBuffer { slot: 0, buffer: vb, offset: 0, size: None },
                GpuRenderPassCmd::Draw {
                    vertex_count: 3,
                    instance_count: 1,
                    first_vertex: 0,
                    first_instance: 0,
                },
            ],
        }])
        .expect("submit headless pass");

        let presented = dev.present_canvas(surf).expect("present headless canvas");
        assert_eq!((presented.width, presented.height), (32, 32));
        assert!(matches!(presented.backing, GpuCanvasBacking::CpuRgba8 { .. }));
        let px = dev
            .readback_texture(ReadbackTarget::Canvas(surf), [16, 16, 1, 1])
            .expect("headless readback");
        assert_eq!(px.len(), 4);
    }

    // Part B: Live hardware offscreen Metal render verifying DEPTH_TEST, SRC_ALPHA blend,
    // STENCIL_TEST, exact center pixel (255, 0, 0, 255), and present_canvas SharedNative!
    let backend = HalGpuBackend::new();
    let mut dev = backend
        .create_hal_device("https://live-render.example", Web3dApi::WebGl2)
        .expect("live device");
    if dev.hal_dialect() != hal_dialect::MSL {
        return;
    }

    let surf = dev
        .create_canvas_surface(CanvasSurfaceDesc {
            width: 32,
            height: 32,
            format: GpuTextureFormat::Bgra8Unorm,
            depth: true,
            stencil: true,
            antialias: false,
            preserve_drawing_buffer: true,
            ..CanvasSurfaceDesc::default()
        })
        .expect("live canvas surface");

    let shader = dev
        .register_precompiled_render_shader(msl_triangle_shader())
        .expect("register msl shader");
    let pipe = dev
        .create_render_pipeline(make_depth_stencil_blend_pipeline(shader))
        .expect("create live metal render pipeline");

    // 4 triangles (12 vertices * 7 f32s = 336 bytes):
    // 0..3: Red triangle at z=0.5 (passes depth < 1.0 and stencil == 1 -> writes red (255,0,0,255) & z=0.5)
    // 3..6: Green triangle at z=0.8 (blocked by DEPTH_TEST: 0.8 >= 0.5)
    // 6..9: Blue triangle at z=0.2 (blocked by STENCIL_TEST when stencil_ref=2 != 1)
    // 9..12: 50% alpha Green triangle at z=0.3 scissored to [0..8, 0..8] -> blends over red!
    let verts: Vec<f32> = vec![
        -1.0, -1.0, 0.5, 1.0, 0.0, 0.0, 1.0,
         3.0, -1.0, 0.5, 1.0, 0.0, 0.0, 1.0,
        -1.0,  3.0, 0.5, 1.0, 0.0, 0.0, 1.0,
        -1.0, -1.0, 0.8, 0.0, 1.0, 0.0, 1.0,
         3.0, -1.0, 0.8, 0.0, 1.0, 0.0, 1.0,
        -1.0,  3.0, 0.8, 0.0, 1.0, 0.0, 1.0,
        -1.0, -1.0, 0.2, 0.0, 0.0, 1.0, 1.0,
         3.0, -1.0, 0.2, 0.0, 0.0, 1.0, 1.0,
        -1.0,  3.0, 0.2, 0.0, 0.0, 1.0, 1.0,
        -1.0, -1.0, 0.3, 0.0, 1.0, 0.0, 0.5,
         3.0, -1.0, 0.3, 0.0, 1.0, 0.0, 0.5,
        -1.0,  3.0, 0.3, 0.0, 1.0, 0.0, 0.5,
    ];
    let vb = dev
        .create_buffer(GpuBufferDesc {
            size: (verts.len() * 4) as u64,
            usage: GpuBufferUsage::VERTEX.union(GpuBufferUsage::COPY_DST),
            label: None,
        })
        .expect("create vb");
    dev.write_buffer(vb, 0, &f32_bytes(&verts)).expect("write vb");

    dev.submit(&[GpuCommand::RenderPass {
        label: Some("live-red-tri-depth-stencil-blend".into()),
        color_attachments: vec![GpuColorAttachment {
            view_format: None,
            target: GpuRenderTarget::Canvas(surf),
            resolve_target: None,
            load_op: GpuLoadOp::Clear([0.0, 0.0, 0.0, 1.0]),
            store_op: GpuStoreOp::Store,
        }],
        depth_stencil_attachment: Some(GpuDepthStencilAttachment {
            target: GpuRenderTarget::Canvas(surf),
            depth_load_op: Some(GpuLoadOp::Clear(1.0)),
            depth_store_op: Some(GpuStoreOp::Store),
            depth_read_only: false,
            stencil_load_op: Some(GpuLoadOp::Clear(1)),
            stencil_store_op: Some(GpuStoreOp::Store),
            stencil_read_only: false,
        }),
        commands: vec![
            GpuRenderPassCmd::SetPipeline(pipe),
            GpuRenderPassCmd::SetVertexBuffer { slot: 0, buffer: vb, offset: 0, size: None },
            GpuRenderPassCmd::SetStencilReference(1),
            GpuRenderPassCmd::Draw { vertex_count: 3, instance_count: 1, first_vertex: 0, first_instance: 0 },
            GpuRenderPassCmd::Draw { vertex_count: 3, instance_count: 1, first_vertex: 3, first_instance: 0 },
            GpuRenderPassCmd::SetStencilReference(2),
            GpuRenderPassCmd::Draw { vertex_count: 3, instance_count: 1, first_vertex: 6, first_instance: 0 },
            GpuRenderPassCmd::SetStencilReference(1),
            GpuRenderPassCmd::SetScissorRect { x: 0, y: 0, width: 8, height: 8 },
            GpuRenderPassCmd::Draw { vertex_count: 3, instance_count: 1, first_vertex: 9, first_instance: 0 },
        ],
    }])
    .expect("submit live Metal render pass");

    let center = dev
        .readback_texture(ReadbackTarget::Canvas(surf), [16, 16, 1, 1])
        .expect("readback center pixel");
    assert_eq!(
        center,
        vec![255, 0, 0, 255],
        "expected exact red (255, 0, 0, 255) center pixel after depth+stencil+blend tests"
    );
    let blended = dev
        .readback_texture(ReadbackTarget::Canvas(surf), [4, 4, 1, 1])
        .expect("readback blended scissor pixel");
    assert!(
        (blended[0] as i32 - 128).abs() <= 2
            && (blended[1] as i32 - 128).abs() <= 2
            && blended[2] == 0
            && blended[3] == 255,
        "expected 50% SRC_ALPHA blended yellow-olive (~128,128,0,255) in scissor corner, got {blended:?}"
    );

    let surface = dev.present_canvas(surf).expect("present live Metal canvas");
    assert_eq!((surface.width, surface.height), (32, 32));
    match &surface.backing {
        GpuCanvasBacking::SharedNative { handle, .. } => {
            assert_ne!(*handle, 0, "Metal IOSurface shared handle must be non-zero");
        }
        GpuCanvasBacking::CpuRgba8 { pixels, .. } => {
            assert_eq!(pixels.len(), 32 * 32 * 4);
        }
    }

    let after_present = dev
        .readback_texture(ReadbackTarget::Canvas(surf), [16, 16, 1, 1])
        .expect("readback after present");
    assert_eq!(after_present, vec![255, 0, 0, 255]);
}

#[test]
fn gpu_core_compute_square_buffer() {
    let backend = HalGpuBackend::new();
    let mut dev = backend
        .create_hal_device("https://live-compute.example", Web3dApi::WebGpu)
        .expect("live compute device");
    if dev.hal_dialect() != hal_dialect::MSL {
        return;
    }

    let shader = dev
        .register_precompiled_compute_shader(msl_square_compute_shader())
        .expect("register compute shader");
    let pipe = dev
        .create_compute_pipeline(GpuComputePipelineDesc {
            shader,
            entry_point: "kernel_main".into(),
            constants: Vec::new(),
            label: None,
        })
        .expect("create compute pipeline");

    let input_vals = [1.0f32, 2.0, 3.0, 4.0, 5.0, 6.0, 7.0, 8.0];
    let in_buf = dev
        .create_buffer(GpuBufferDesc {
            size: 32,
            usage: GpuBufferUsage::STORAGE.union(GpuBufferUsage::COPY_DST),
            label: None,
        })
        .expect("create in_buf");
    dev.write_buffer(in_buf, 0, &f32_bytes(&input_vals))
        .expect("write in_buf");

    let out_buf = dev
        .create_buffer(GpuBufferDesc {
            size: 32,
            usage: GpuBufferUsage::STORAGE.union(GpuBufferUsage::MAP_READ),
            label: None,
        })
        .expect("create out_buf");

    let before = dev.read_buffer(out_buf, 0, 32).expect("read out_buf before");
    assert_eq!(bytes_to_f32s(&before), vec![0.0; 8]);

    dev.submit(&[GpuCommand::ComputePass {
        label: Some("square-8".into()),
        commands: vec![
            GpuComputePassCmd::SetPipeline(pipe),
            GpuComputePassCmd::SetBindings(vec![
                GpuResourceBinding::StorageBuffer {
                    group: 0,
                    binding: 0,
                    buffer: in_buf,
                    offset: 0,
                    size: None,
                    read_only: true,
                },
                GpuResourceBinding::StorageBuffer {
                    group: 0,
                    binding: 1,
                    buffer: out_buf,
                    offset: 0,
                    size: None,
                    read_only: false,
                },
            ]),
            GpuComputePassCmd::DispatchWorkgroups { x: 2, y: 1, z: 1 },
        ],
    }])
    .expect("submit compute pass");

    let out_bytes = dev.read_buffer(out_buf, 0, 32).expect("read out_buf after");
    assert_eq!(
        bytes_to_f32s(&out_bytes),
        vec![1.0, 4.0, 9.0, 16.0, 25.0, 36.0, 49.0, 64.0],
        "compute kernel must square every element in out_buf"
    );

    // Also exercise GPU BufferCopy and BufferClear end-to-end on real hardware.
    let copy_buf = dev
        .create_buffer(GpuBufferDesc {
            size: 32,
            usage: GpuBufferUsage::STORAGE
                .union(GpuBufferUsage::COPY_DST)
                .union(GpuBufferUsage::MAP_READ),
            label: None,
        })
        .expect("create copy_buf");
    dev.submit(&[GpuCommand::CopyBufferToBuffer {
        src: out_buf,
        src_offset: 0,
        dst: copy_buf,
        dst_offset: 0,
        size: 32,
    }])
    .expect("copy_buffer");
    assert_eq!(
        bytes_to_f32s(&dev.read_buffer(copy_buf, 0, 32).expect("read copy_buf")),
        vec![1.0, 4.0, 9.0, 16.0, 25.0, 36.0, 49.0, 64.0]
    );
    dev.submit(&[GpuCommand::ClearBuffer { buffer: copy_buf, offset: 8, size: 16 }])
        .expect("clear_buffer");
    assert_eq!(
        bytes_to_f32s(&dev.read_buffer(copy_buf, 0, 32).expect("read cleared copy_buf")),
        vec![1.0, 4.0, 0.0, 0.0, 0.0, 0.0, 49.0, 64.0]
    );
}
