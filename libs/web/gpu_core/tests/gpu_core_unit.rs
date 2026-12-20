#![forbid(unsafe_code)]

//! Unit and security invariant tests for `makepad-web-gpu-core`:
//! - `gpu_core_index_validator_oob_blocked`
//! - `gpu_core_zero_init_buffers_and_textures`
//! - `gpu_core_vao_repack_cache_and_instancing`
//! - `gpu_core_origin_quota_and_context_eviction`
//! - `gpu_core_ipc_wire_roundtrip`

use std::collections::HashMap;
use std::sync::Arc;

use makepad_hal::types::{dialect as hal_dialect, pipeline_binding, Id as HalId};
use makepad_web_gpu_core::buffer::{
    widen_u8_indices_to_u16, BoundVertexBuffer, BufferEntry, IndexChunkCache, CHUNK_INDICES,
};
use makepad_web_gpu_core::ipc_stub::{
    decode_batch, decode_request, decode_response, encode_batch, encode_request, encode_response,
    GpuPresentedFrame, GpuWireRequest, GpuWireResponse,
};
use makepad_web_gpu_core::{
    HalBackendMode, HalGpuBackend, PrecompiledRenderShader, VaoRepackCache,
};
use makepad_web_types::{
    CanvasHandle, CanvasSurfaceDesc, ExternalSurfaceId, GpuBackend, GpuBufferDesc, GpuBufferId, GpuBufferUsage, GpuCanvasBacking,
    GpuCanvasSurface, GpuColorAttachment, GpuColorTargetState, GpuColorWrite, GpuCommand,
    GpuCullMode, GpuDevice, GpuDeviceEvent, GpuError, GpuFrontFace, GpuIndexFormat, GpuLimits,
    GpuLoadOp, GpuPrimitiveTopology, GpuRenderPassCmd, GpuRenderPipelineDesc, GpuRenderTarget,
    GpuStoreOp, GpuSurfaceId, GpuSurfaceLease, GpuTexDataLayout, GpuTextureAspect, GpuTextureDesc,
    GpuTextureDimension, GpuTextureFormat, GpuTextureUsage, GpuTextureWriteDst,
    GpuVertexAttribute, GpuVertexBufferLayout, GpuVertexFormat, GpuVertexStepMode, ReadbackTarget,
    SurfaceLeaseToken, SurfaceSlotId, Web3dApi,
};

fn dummy_headless_shader() -> PrecompiledRenderShader {
    PrecompiledRenderShader {
        dialect: hal_dialect::NONE,
        code: b"headless_stub".to_vec(),
        bindings: vec![
            pipeline_binding::NONE,
            pipeline_binding::NONE,
            pipeline_binding::NONE,
            pipeline_binding::NONE,
            pipeline_binding::NONE,
            0,
        ],
        vertex_layout: vec![12, 0, 2, 3],
        storage: Vec::new(),
        storage_push_size: 0,
        instance_stride_words: 0,
        texture_count: 0,
    }
}

fn f32_bytes(vals: &[f32]) -> Vec<u8> {
    let mut out = Vec::with_capacity(vals.len() * 4);
    for &v in vals {
        out.extend_from_slice(&v.to_le_bytes());
    }
    out
}

fn u16_bytes(vals: &[u16]) -> Vec<u8> {
    let mut out = Vec::with_capacity(vals.len() * 2);
    for &v in vals {
        out.extend_from_slice(&v.to_le_bytes());
    }
    out
}

fn words_as_f32s(words: &[u32]) -> Vec<f32> {
    words.iter().map(|&w| f32::from_bits(w)).collect()
}

fn f32_to_f16_bits(v: f32) -> u16 {
    let bits = v.to_bits();
    let sign = ((bits >> 16) & 0x8000) as u16;
    let exp = ((bits >> 23) & 0xff) as i32 - 127 + 15;
    let mant = (bits & 0x007f_ffff) >> 13;
    if exp <= 0 {
        sign
    } else if exp >= 31 {
        sign | 0x7c00
    } else {
        sign | ((exp as u16) << 10) | (mant as u16)
    }
}

#[test]
fn gpu_core_index_validator_oob_blocked() {
    let backend = HalGpuBackend::new_headless();
    let mut dev = backend
        .create_hal_device("https://index-test.example", Web3dApi::WebGl2)
        .expect("create headless device");
    let surf = dev
        .create_canvas_surface(CanvasSurfaceDesc {
            width: 16,
            height: 16,
            format: GpuTextureFormat::Rgba8Unorm,
            depth: false,
            stencil: false,
            antialias: false,
            preserve_drawing_buffer: true,
            ..CanvasSurfaceDesc::default()
        })
        .expect("create surface");
    let shader = dev
        .register_precompiled_render_shader(dummy_headless_shader())
        .expect("register shader");
    let pipe = dev
        .create_render_pipeline(GpuRenderPipelineDesc {
            shader,
            fragment_shader: None,
            vertex_entry: "vertex_main".into(),
            fragment_entry: Some("fragment_main".into()),
            vertex_constants: Vec::new(),
            fragment_constants: Vec::new(),
            vertex_buffers: vec![GpuVertexBufferLayout {
                array_stride: 12,
                step_mode: GpuVertexStepMode::Vertex,
                attributes: vec![GpuVertexAttribute {
                    shader_location: 0,
                    offset: 0,
                    format: GpuVertexFormat::Float32x3,
                }],
            }],
            topology: GpuPrimitiveTopology::TriangleList,
            strip_index_format: None,
            front_face: GpuFrontFace::Ccw,
            cull_mode: GpuCullMode::None,
            unclipped_depth: false,
            depth_stencil: None,
            color_targets: vec![Some(GpuColorTargetState {
                format: GpuTextureFormat::Rgba8Unorm,
                blend: None,
                write_mask: GpuColorWrite::ALL,
            })],
            sample_count: 1,
            sample_mask: u32::MAX,
            alpha_to_coverage: false,
            is_webgl: true,
            depth_slots: 0,
            label: None,
        })
        .expect("create render pipeline");

    // 3 vertices (36 bytes) and 6 u16 indices: [0, 1, 2, 0, 2, 99]
    let vb = dev
        .create_buffer(GpuBufferDesc {
            size: 36,
            usage: GpuBufferUsage::VERTEX.union(GpuBufferUsage::COPY_DST),
            label: None,
        })
        .expect("vb");
    dev.write_buffer(vb, 0, &f32_bytes(&[0.0, 0.5, 0.0, -0.5, -0.5, 0.0, 0.5, -0.5, 0.0]))
        .expect("write vb");

    let ib = dev
        .create_buffer(GpuBufferDesc {
            size: 12,
            usage: GpuBufferUsage::INDEX.union(GpuBufferUsage::COPY_DST),
            label: None,
        })
        .expect("ib");
    dev.write_buffer(ib, 0, &u16_bytes(&[0, 1, 2, 0, 2, 99]))
        .expect("write ib");

    let run_indexed = |dev: &mut makepad_web_gpu_core::HalGpuDevice, count: u32, base_vertex: i32| {
        dev.submit(&[GpuCommand::RenderPass {
            label: None,
            color_attachments: vec![GpuColorAttachment {
                view_format: None,
                target: GpuRenderTarget::Canvas(surf),
                resolve_target: None,
                load_op: GpuLoadOp::Clear([0.0, 0.0, 0.0, 1.0]),
                store_op: GpuStoreOp::Store,
            }],
            depth_stencil_attachment: None,
            commands: vec![
                GpuRenderPassCmd::SetPipeline(pipe),
                GpuRenderPassCmd::SetVertexBuffer { slot: 0, buffer: vb, offset: 0, size: None },
                GpuRenderPassCmd::SetIndexBuffer {
                    buffer: ib,
                    format: GpuIndexFormat::Uint16,
                    offset: 0,
                    size: None,
                },
                GpuRenderPassCmd::DrawIndexed {
                    index_count: count,
                    instance_count: 1,
                    first_index: 0,
                    base_vertex,
                    first_instance: 0,
                },
            ],
        }])
    };

    // Indices 0..3 -> [0, 1, 2] fits within 3 vertices: succeeds.
    assert!(run_indexed(&mut dev, 3, 0).is_ok());

    // Indices 0..6 -> includes 99 >= 3: MUST be rejected with Validation error.
    let err = run_indexed(&mut dev, 6, 0).expect_err("index 99 must be blocked");
    assert!(matches!(err, GpuError::Validation(_)), "unexpected error: {err:?}");

    // Negative base_vertex underflowing vertex 0 must also be rejected.
    let neg_err = run_indexed(&mut dev, 3, -1).expect_err("negative vertex index must be blocked");
    assert!(matches!(neg_err, GpuError::Validation(_)));

    // Fix index 5 from 99 -> 1; cache invalidates and draw 0..6 now succeeds.
    dev.write_buffer(ib, 10, &1u16.to_le_bytes()).expect("patch index 5");
    assert!(run_indexed(&mut dev, 6, 0).is_ok());

    // Multi-chunk dirty isolation: 1024 u16 indices = 4 chunks of CHUNK_INDICES (256).
    let mut big = vec![0u16; CHUNK_INDICES * 4];
    big[300] = 77;
    big[900] = 500;
    let mut raw = u16_bytes(&big);
    let mut cache = IndexChunkCache::new(raw.len());
    cache.invalidate_byte_range(0, raw.len());
    assert_eq!(cache.dirty_chunk_count(GpuIndexFormat::Uint16, false), 4);
    assert_eq!(
        cache.max_index_in_range(&raw, 0, 0, (CHUNK_INDICES * 4) as u32, GpuIndexFormat::Uint16, false).unwrap(),
        Some(500)
    );
    assert_eq!(cache.recomputed_chunks, 4);
    assert_eq!(cache.dirty_chunk_count(GpuIndexFormat::Uint16, false), 0);

    // Patching 1 index in chunk 3 invalidates ONLY 1 chunk!
    raw[900 * 2..900 * 2 + 2].copy_from_slice(&42u16.to_le_bytes());
    cache.invalidate_byte_range(900 * 2, 2);
    assert_eq!(cache.dirty_chunk_count(GpuIndexFormat::Uint16, false), 1);
    assert_eq!(
        cache.max_index_in_range(&raw, 0, 0, (CHUNK_INDICES * 4) as u32, GpuIndexFormat::Uint16, false).unwrap(),
        Some(77)
    );
    assert_eq!(cache.recomputed_chunks, 5);

    // Primitive restart sentinel 0xFFFF ignored on strip topologies.
    raw[0..2].copy_from_slice(&u16::MAX.to_le_bytes());
    cache.invalidate_byte_range(0, 2);
    assert_eq!(
        cache.max_index_in_range(&raw, 0, 0, (CHUNK_INDICES * 4) as u32, GpuIndexFormat::Uint16, true).unwrap(),
        Some(77)
    );

    // u8 -> u16 widening for WebGL1 UNSIGNED_BYTE indices.
    assert_eq!(widen_u8_indices_to_u16(&[0, 1, 255]), u16_bytes(&[0, 1, 255]));
}

#[test]
fn gpu_core_zero_init_buffers_and_textures() {
    for mode in [HalBackendMode::Headless, HalBackendMode::Auto] {
        let backend = HalGpuBackend::with_mode_and_limits(mode, GpuLimits::DEFAULT);
        let mut dev = backend
            .create_hal_device("https://zero-init.example", Web3dApi::WebGpu)
            .expect("create device");

        for usage in [
            GpuBufferUsage::VERTEX.union(GpuBufferUsage::MAP_READ),
            GpuBufferUsage::INDEX.union(GpuBufferUsage::MAP_READ),
            GpuBufferUsage::UNIFORM.union(GpuBufferUsage::MAP_READ),
            GpuBufferUsage::STORAGE.union(GpuBufferUsage::MAP_READ),
        ] {
            let b = dev
                .create_buffer(GpuBufferDesc { size: 128, usage, label: None })
                .expect("create buffer");
            let bytes = dev.read_buffer(b, 0, 128).expect("read newly created buffer");
            assert_eq!(bytes.len(), 128);
            assert!(
                bytes.iter().all(|&x| x == 0),
                "buffer {usage:?} on {:?} leaked non-zero bytes",
                mode
            );
            dev.destroy_buffer(b);
        }

        let tex_usage = GpuTextureUsage::TEXTURE_BINDING
            .union(GpuTextureUsage::COPY_DST)
            .union(GpuTextureUsage::COPY_SRC);
        let tex = dev
            .create_texture(GpuTextureDesc {
                dimension: GpuTextureDimension::D2,
                width: 8,
                height: 8,
                depth_or_array_layers: 1,
                mip_level_count: 1,
                sample_count: 1,
                format: GpuTextureFormat::Rgba8Unorm,
                usage: tex_usage,
                is_cubemap: false,
                is_array: false,
                label: None,
            })
            .expect("create texture");
        let px = dev
            .readback_texture(
                ReadbackTarget::Texture { id: tex, mip_level: 0, array_layer: 0 },
                [0, 0, 8, 8],
            )
            .expect("readback zero texture");
        assert_eq!(px.len(), 8 * 8 * 4);
        assert!(px.iter().all(|&b| b == 0), "newly created texture must be zeroed");

        // Partial write on a second fresh texture zero-initializes untouched texels first.
        let tex2 = dev
            .create_texture(GpuTextureDesc {
                width: 8,
                height: 8,
                format: GpuTextureFormat::Rgba8Unorm,
                usage: tex_usage,
                ..GpuTextureDesc::default()
            })
            .expect("create texture 2");
        let patch = [200u8, 100, 50, 255];
        dev.write_texture(
            GpuTextureWriteDst {
                texture: tex2,
                mip_level: 0,
                origin: [4, 4, 0],
                aspect: GpuTextureAspect::All,
            },
            &patch,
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
        .expect("partial write_texture");
        let corner = dev
            .readback_texture(
                ReadbackTarget::Texture { id: tex2, mip_level: 0, array_layer: 0 },
                [0, 0, 1, 1],
            )
            .expect("readback untouched corner");
        assert_eq!(corner, vec![0, 0, 0, 0]);
        if !dev.is_headless() {
            let written = dev
                .readback_texture(
                    ReadbackTarget::Texture { id: tex2, mip_level: 0, array_layer: 0 },
                    [4, 4, 1, 1],
                )
                .expect("readback written pixel");
            assert_eq!(written, vec![200, 100, 50, 255]);
        }
    }
}

#[test]
fn gpu_core_vao_repack_cache_and_instancing() {
    let mut buffers: HashMap<GpuBufferId, BufferEntry> = HashMap::new();

    // VBO 0: 3 vertices of Float32x3 positions
    let mut pos_entry = BufferEntry::new(HalId::new(1, 1), 36, GpuBufferUsage::VERTEX).unwrap();
    pos_entry.write_shadow(0, &f32_bytes(&[1.0, 2.0, 3.0, 4.0, 5.0, 6.0, 7.0, 8.0, 9.0]));
    buffers.insert(GpuBufferId(1), pos_entry);

    // VBO 1: 3 vertices of Snorm8x4 normals
    let mut nrm_entry = BufferEntry::new(HalId::new(2, 1), 12, GpuBufferUsage::VERTEX).unwrap();
    nrm_entry.write_shadow(
        0,
        &[
            127u8, 0, 0, 127,
            0, 127, 0, 127,
            0x81, 0, 127, 0, // -127 -> -1.0
        ],
    );
    buffers.insert(GpuBufferId(2), nrm_entry);

    // VBO 2: 3 vertices of Float16x2 UVs
    let mut uv_entry = BufferEntry::new(HalId::new(3, 1), 12, GpuBufferUsage::VERTEX).unwrap();
    let uvs = [
        f32_to_f16_bits(0.0), f32_to_f16_bits(1.0),
        f32_to_f16_bits(0.5), f32_to_f16_bits(0.25),
        f32_to_f16_bits(1.0), f32_to_f16_bits(0.0),
    ];
    uv_entry.write_shadow(0, &u16_bytes(&uvs));
    buffers.insert(GpuBufferId(3), uv_entry);

    // VBO 3: 2 instanced Float32x4x4 (mat4) with divisor = 2 across 4 instances
    let mut mat_entry = BufferEntry::new(HalId::new(4, 1), 128, GpuBufferUsage::VERTEX).unwrap();
    let mat0: Vec<f32> = (1..=16).map(|i| i as f32).collect();
    let mat1: Vec<f32> = (101..=116).map(|i| i as f32).collect();
    let mut mat_bytes = f32_bytes(&mat0);
    mat_bytes.extend_from_slice(&f32_bytes(&mat1));
    mat_entry.write_shadow(0, &mat_bytes);
    buffers.insert(GpuBufferId(4), mat_entry);

    let layouts = vec![
        GpuVertexBufferLayout {
            array_stride: 12,
            step_mode: GpuVertexStepMode::Vertex,
            attributes: vec![GpuVertexAttribute {
                shader_location: 0,
                offset: 0,
                format: GpuVertexFormat::Float32x3,
            }],
        },
        GpuVertexBufferLayout {
            array_stride: 4,
            step_mode: GpuVertexStepMode::Vertex,
            attributes: vec![GpuVertexAttribute {
                shader_location: 1,
                offset: 0,
                format: GpuVertexFormat::Snorm8x4,
            }],
        },
        GpuVertexBufferLayout {
            array_stride: 4,
            step_mode: GpuVertexStepMode::Vertex,
            attributes: vec![GpuVertexAttribute {
                shader_location: 2,
                offset: 0,
                format: GpuVertexFormat::Float16x2,
            }],
        },
        GpuVertexBufferLayout {
            array_stride: 64,
            step_mode: GpuVertexStepMode::Instance { divisor: 2 },
            attributes: vec![
                GpuVertexAttribute { shader_location: 3, offset: 0, format: GpuVertexFormat::Float32x4 },
                GpuVertexAttribute { shader_location: 4, offset: 16, format: GpuVertexFormat::Float32x4 },
                GpuVertexAttribute { shader_location: 5, offset: 32, format: GpuVertexFormat::Float32x4 },
                GpuVertexAttribute { shader_location: 6, offset: 48, format: GpuVertexFormat::Float32x4 },
            ],
        },
        GpuVertexBufferLayout {
            array_stride: 16,
            step_mode: GpuVertexStepMode::Vertex,
            attributes: vec![GpuVertexAttribute {
                shader_location: 7,
                offset: 0,
                format: GpuVertexFormat::Float32x4,
            }],
        },
    ];

    let mut bound_vbs = HashMap::new();
    bound_vbs.insert(0, BoundVertexBuffer { buffer: GpuBufferId(1), offset: 0, size: 36 });
    bound_vbs.insert(1, BoundVertexBuffer { buffer: GpuBufferId(2), offset: 0, size: 12 });
    bound_vbs.insert(2, BoundVertexBuffer { buffer: GpuBufferId(3), offset: 0, size: 12 });
    bound_vbs.insert(3, BoundVertexBuffer { buffer: GpuBufferId(4), offset: 0, size: 128 });
    let mut const_attrs = HashMap::new();
    const_attrs.insert(7, [0.25, 0.5, 0.75, 1.0]);

    let mut cache = VaoRepackCache::new();
    let (entry, evicted) = cache
        .get_or_repack(0xCAFE, 0, &layouts, &bound_vbs, &buffers, &const_attrs, 0, 3, 0, 4)
        .expect("initial repack");
    assert!(evicted.is_empty());
    assert_eq!(entry.output.vertex_stride_words, 13);
    assert_eq!(entry.output.vertex_words.len(), 39);
    let v2 = words_as_f32s(&entry.output.vertex_words[26..39]);
    assert_eq!(&v2[0..3], &[7.0, 8.0, 9.0]);
    assert!((v2[3] - (-1.0)).abs() < 1e-5 && (v2[5] - 1.0).abs() < 1e-5);
    assert!((v2[7] - 1.0).abs() < 1e-3 && v2[8].abs() < 1e-3);
    assert_eq!(&v2[9..13], &[0.25, 0.5, 0.75, 1.0]);

    assert_eq!(entry.output.instance_stride_words, 16);
    assert_eq!(entry.output.instance_words.len(), 64);
    let inst = words_as_f32s(&entry.output.instance_words);
    assert_eq!(&inst[0..16], &mat0[..]);
    assert_eq!(&inst[16..32], &mat0[..]);
    assert_eq!(&inst[32..48], &mat1[..]);
    assert_eq!(&inst[48..64], &mat1[..]);
    assert_eq!((cache.hits, cache.misses), (0, 1));

    // O(1) cache hit with unchanged buffer generations
    let (_, _) = cache
        .get_or_repack(0xCAFE, 0, &layouts, &bound_vbs, &buffers, &const_attrs, 0, 3, 0, 4)
        .expect("cache hit");
    assert_eq!((cache.hits, cache.misses), (1, 1));

    // Mutating VBO 0 bumps its generation -> cache miss & fresh repack
    buffers
        .get_mut(&GpuBufferId(1))
        .unwrap()
        .write_shadow(0, &f32_bytes(&[99.0, 98.0, 97.0]));
    let (entry2, _) = cache
        .get_or_repack(0xCAFE, 0, &layouts, &bound_vbs, &buffers, &const_attrs, 0, 3, 0, 4)
        .expect("repack after write");
    assert_eq!(&words_as_f32s(&entry2.output.vertex_words[0..3]), &[99.0, 98.0, 97.0]);
    assert_eq!((cache.hits, cache.misses), (1, 2));

    let mut raw = layouts.clone();
    raw[1].attributes[0].format = GpuVertexFormat::Sint8x4;
    let (entry, _) = cache.get_or_repack(0xCAFF, 0, &raw, &bound_vbs, &buffers, &const_attrs, 0, 3, 0, 4).unwrap();
    assert_eq!(entry.output.vertex_words[29] as i32, -127);
    let (entry, _) = cache.get_or_repack(0xCAFF, 1 << 1, &raw, &bound_vbs, &buffers, &const_attrs, 0, 3, 0, 4).unwrap();
    assert_eq!(f32::from_bits(entry.output.vertex_words[29]), -127.0);
    assert_eq!((cache.hits, cache.misses), (1, 4));

    let start = std::time::Instant::now();
    for _ in 0..16384 {
        let (entry, evicted) = cache.get_or_repack(
            0xCAFE, 0, &layouts, &bound_vbs, &buffers, &const_attrs, 0, 3, 0, 4,
        ).unwrap();
        assert!(evicted.is_empty());
        assert_eq!(f32::from_bits(entry.output.vertex_words[0]), 99.0);
    }
    println!("16384 cached repacks: {:?}", start.elapsed());
    assert_eq!((cache.hits, cache.misses), (16385, 4));

    // Location 0 is supplied by a buffer and location 7 by a constant.
    const_attrs.insert(0, [42.0; 4]);
    cache.get_or_repack(0xCAFE, 0, &layouts, &bound_vbs, &buffers, &const_attrs, 0, 3, 0, 4).unwrap();
    assert_eq!((cache.hits, cache.misses), (16386, 4));
    const_attrs.insert(7, [-0.0, 0.0, 0.0, 1.0]);
    let (fresh, _) = cache.get_or_repack(0xCAFE, 0, &layouts, &bound_vbs, &buffers, &const_attrs, 0, 3, 0, 4).unwrap();
    assert_eq!(fresh.output.vertex_words[9], (-0.0f32).to_bits());
    assert_eq!(cache.misses, 5);
    const_attrs.clear();
    let (defaults, _) = cache.get_or_repack(0xCAFE, 0, &layouts, &bound_vbs, &buffers, &const_attrs, 0, 3, 0, 4).unwrap();
    assert_eq!(&defaults.output.vertex_words[9..13], &[0, 0, 0, 1.0f32.to_bits()]);
    assert_eq!(cache.misses, 6);

    // A failed lookup may have filled only a prefix of the reusable key.
    bound_vbs.get_mut(&3).unwrap().buffer = GpuBufferId(99);
    assert!(matches!(
        cache.get_or_repack(0xCAFE, 0, &layouts, &bound_vbs, &buffers, &const_attrs, 0, 3, 0, 4),
        Err(GpuError::Validation(_))
    ));
    bound_vbs.get_mut(&3).unwrap().buffer = GpuBufferId(4);
    cache.get_or_repack(0xCAFE, 0, &layouts, &bound_vbs, &buffers, &const_attrs, 0, 3, 0, 4).unwrap();
    assert_eq!((cache.hits, cache.misses), (16387, 6));
}

/// A pass's draws keep the repacked buffers they recorded: the cache evicts only entries no
/// draw of the pass being prepared uses, and grows past its capacity for a pass that needs more.
#[test]
fn vao_repack_cache_keeps_the_buffers_of_the_pass_being_prepared() {
    let mut buffers = HashMap::new();
    let mut pos = BufferEntry::new(HalId::new(1, 1), 12, GpuBufferUsage::VERTEX).unwrap();
    pos.write_shadow(0, &f32_bytes(&[1.0, 2.0, 3.0]));
    buffers.insert(GpuBufferId(1), pos);
    let layouts = vec![GpuVertexBufferLayout {
        array_stride: 12,
        step_mode: GpuVertexStepMode::Vertex,
        attributes: vec![GpuVertexAttribute { shader_location: 0, offset: 0, format: GpuVertexFormat::Float32x3 }],
    }];
    let mut bound_vbs = HashMap::new();
    bound_vbs.insert(0, BoundVertexBuffer { buffer: GpuBufferId(1), offset: 0, size: 12 });
    let consts = HashMap::new();
    let draw = |cache: &mut VaoRepackCache, sig: u32| {
        let (entry, evicted) = cache
            .get_or_repack(u64::from(sig), 0, &layouts, &bound_vbs, &buffers, &consts, 0, 1, 0, 1)
            .expect("repack");
        entry.vb_hal_id.get_or_insert(HalId::new(sig + 100, 1));
        evicted
    };

    let mut cache = VaoRepackCache::new();
    let n = VaoRepackCache::CAPACITY as u32 + 8;
    cache.begin_pass();
    for sig in 0..n {
        assert_eq!(draw(&mut cache, sig), Vec::new(), "draw {sig} evicted a buffer its own pass draws from");
    }
    assert_eq!(cache.len(), n as usize);

    // The next pass reuses draw 0, then trims the cache back with the oldest entries it does not use.
    cache.begin_pass();
    assert_eq!(draw(&mut cache, 0), Vec::new());
    let evicted = draw(&mut cache, n);
    assert_eq!(evicted, (1..=9).map(|sig| HalId::new(sig + 100, 1)).collect::<Vec<_>>());
    assert_eq!(cache.len(), VaoRepackCache::CAPACITY);
    assert_eq!((cache.hits, cache.misses), (1, u64::from(n) + 1));
}

#[test]
fn gpu_core_origin_quota_and_context_eviction() {
    let limits = GpuLimits {
        max_vram_bytes_per_origin: 4096,
        max_contexts_per_origin: 4,
        ..GpuLimits::DEFAULT
    };
    let backend = HalGpuBackend::with_mode_and_limits(HalBackendMode::Headless, limits);

    // 1. Per-origin VRAM quota enforcement & release
    let mut ctx1 = backend
        .create_hal_device("https://origin-a.example", Web3dApi::WebGl2)
        .expect("ctx1");
    let b1 = ctx1
        .create_buffer(GpuBufferDesc { size: 2048, usage: GpuBufferUsage::VERTEX, label: None })
        .expect("b1 2048");
    let _b2 = ctx1
        .create_buffer(GpuBufferDesc { size: 2048, usage: GpuBufferUsage::VERTEX, label: None })
        .expect("b2 2048");
    let over = ctx1
        .create_buffer(GpuBufferDesc { size: 512, usage: GpuBufferUsage::VERTEX, label: None })
        .expect_err("exceeds 4096 VRAM cap");
    assert!(matches!(over, GpuError::QuotaExceeded(_)));

    ctx1.destroy_buffer(b1);
    let _b3 = ctx1
        .create_buffer(GpuBufferDesc { size: 2048, usage: GpuBufferUsage::VERTEX, label: None })
        .expect("b3 after destroy");

    // 2. LRU context eviction when opening 5th context on same origin (cap = 4)
    let ctx2 = backend
        .create_hal_device("https://origin-a.example", Web3dApi::WebGl2)
        .expect("ctx2");
    let ctx3 = backend
        .create_hal_device("https://origin-a.example", Web3dApi::WebGl2)
        .expect("ctx3");
    let ctx4 = backend
        .create_hal_device("https://origin-a.example", Web3dApi::WebGl2)
        .expect("ctx4");
    assert!(ctx1.is_lost().is_none());

    let ctx5 = backend
        .create_hal_device("https://origin-a.example", Web3dApi::WebGl2)
        .expect("ctx5");
    assert!(ctx1.is_lost().is_some(), "oldest context ctx1 must be evicted");
    let events = ctx1.poll();
    assert!(
        events.iter().any(|e| matches!(e, GpuDeviceEvent::DeviceLost { .. })),
        "evicted context must report DeviceLost event"
    );
    let after_loss =
        ctx1.create_buffer(GpuBufferDesc { size: 16, usage: GpuBufferUsage::VERTEX, label: None });
    assert!(matches!(after_loss, Err(GpuError::ContextLost(_))));
    assert!(ctx2.is_lost().is_none());
    assert!(ctx3.is_lost().is_none());
    assert!(ctx4.is_lost().is_none());
    assert!(ctx5.is_lost().is_none());

    // 3. Separate origin has independent quota & survives destroy_origin(origin-a).
    let mut other = backend
        .create_hal_device("https://origin-b.example", Web3dApi::WebGpu)
        .expect("origin-b");
    let _ob = other
        .create_buffer(GpuBufferDesc { size: 4096, usage: GpuBufferUsage::STORAGE, label: None })
        .expect("origin-b gets full independent 4096 budget");

    let snap = backend.stats_snapshot();
    assert_eq!(snap.total_contexts, 5);
    assert!(snap.device_lost_count >= 1);

    backend.destroy_origin("https://origin-a.example");
    assert!(ctx2.is_lost().is_some());
    assert!(ctx3.is_lost().is_some());
    assert!(ctx4.is_lost().is_some());
    assert!(ctx5.is_lost().is_some());
    assert!(other.is_lost().is_none());
    let q = other
        .create_buffer(GpuBufferDesc { size: 16, usage: GpuBufferUsage::COPY_DST, label: None })
        .expect_err("origin-b still hits quota, not context loss");
    assert!(matches!(q, GpuError::QuotaExceeded(_)));
    let snap2 = backend.stats_snapshot();
    assert_eq!(snap2.total_contexts, 1);
    other.lose_context("test loss");
    let mut restored = backend.create_hal_device("https://origin-b.example", Web3dApi::WebGl2).expect("replacement");
    restored.create_buffer(GpuBufferDesc { size: 4096, usage: GpuBufferUsage::STORAGE, label: None })
        .expect("lost context releases its full quota while its handle is alive");
    let surface = CanvasSurfaceDesc { width: 2, height: 2, antialias: false, ..Default::default() };
    assert!(matches!(restored.create_canvas_surface(surface), Err(GpuError::QuotaExceeded(_))));
    assert!(matches!(restored.create_canvas_surface(CanvasSurfaceDesc { width: 256, height: 256, ..surface }),
        Err(GpuError::OutOfMemory(_))), "evicting another context cannot fit an oversized surface");
    drop(other);
    assert!(matches!(restored.create_buffer(GpuBufferDesc { size: 16, usage: GpuBufferUsage::COPY_DST, label: None }),
        Err(GpuError::QuotaExceeded(_))), "dropping the lost handle must not release the replacement's storage");
}

#[test]
fn gpu_core_ipc_wire_roundtrip() {
    let canvas = ExternalSurfaceId::Canvas(CanvasHandle(9));
    let reqs = vec![
        GpuWireRequest::CreateDevice { origin: "https://threejs.org".into(), api: Web3dApi::WebGpu },
        GpuWireRequest::CreateBuffer {
            desc: GpuBufferDesc {
                size: 4096,
                usage: GpuBufferUsage::VERTEX.union(GpuBufferUsage::COPY_DST),
                label: None,
            },
        },
        GpuWireRequest::WriteBuffer {
            id: GpuBufferId(3),
            offset: 16,
            data: vec![1, 2, 3, 4],
        },
        GpuWireRequest::ReadBuffer { id: GpuBufferId(3), offset: 0, len: 64 },
        GpuWireRequest::CopyBuffer {
            src: GpuBufferId(3),
            src_off: 0,
            dst: GpuBufferId(4),
            dst_off: 16,
            len: 32,
        },
        GpuWireRequest::ClearBuffer { id: GpuBufferId(4), offset: 0, len: 32 },
        GpuWireRequest::CreateCanvasSurface { desc: CanvasSurfaceDesc::default() },
        GpuWireRequest::PresentCanvas { id: GpuSurfaceId(9), surface: canvas },
        GpuWireRequest::SignalFence { fence_id: 77 },
        GpuWireRequest::DestroyOrigin { origin: "https://threejs.org".into() },
    ];
    for r in &reqs {
        let encoded = encode_request(r).expect("encode request");
        let decoded = decode_request(&encoded).expect("decode request");
        assert_eq!(&decoded, r);
    }
    assert_eq!(decode_batch(&encode_batch(&reqs).expect("encode batch")).expect("decode batch"), reqs);

    // A shared frame crosses as its host surface, revision and lease; its native handle never does.
    let native = 0x1234_5678_9abc_def0_u64;
    let lease = SurfaceLeaseToken {
        context_id: 1,
        process_incarnation: 2,
        slot: SurfaceSlotId { surface_id: GpuSurfaceId(3), surface_incarnation: 1, slot_index: 0 },
        frame_seq: 4,
        backing_alloc: 5,
    };
    let shared = |lease: Option<SurfaceLeaseToken>| GpuCanvasSurface {
        frame_id: 11,
        width: 800,
        height: 600,
        backing: GpuCanvasBacking::SharedNative { handle: native, flip_y: false },
        lease: lease.map(GpuSurfaceLease::from_token),
    };
    assert!(GpuPresentedFrame::new(canvas, 1, &shared(None)).is_err(), "a native frame without its lease cannot cross");
    let leased = GpuPresentedFrame::new(canvas, 1, &shared(Some(lease))).expect("a leased frame crosses");
    let cpu = GpuCanvasSurface {
        frame_id: 12,
        width: 2,
        height: 1,
        backing: GpuCanvasBacking::CpuRgba8 {
            pixels: Arc::new(vec![255, 0, 0, 255, 0, 255, 0, 255]),
            flip_y: true,
        },
        lease: None,
    };
    let cpu = GpuPresentedFrame::new(canvas, 2, &cpu).expect("CPU pixels cross");
    let short = GpuCanvasSurface {
        frame_id: 13,
        width: 2,
        height: 2,
        backing: GpuCanvasBacking::CpuRgba8 { pixels: Arc::new(vec![0; 15]), flip_y: false },
        lease: None,
    };
    assert!(GpuPresentedFrame::new(canvas, 3, &short).is_err(), "CPU pixels must fit their size");

    let resps = vec![
        GpuWireResponse::Ok,
        GpuWireResponse::BufferId(GpuBufferId(42)),
        GpuWireResponse::SurfaceId(GpuSurfaceId(7)),
        GpuWireResponse::Bytes(vec![9, 8, 7]),
        GpuWireResponse::Presented(leased),
        GpuWireResponse::Presented(cpu),
        GpuWireResponse::Error(GpuError::QuotaExceeded("quota exceeded".into())),
    ];
    for r in &resps {
        let encoded = encode_response(r).expect("encode response");
        assert!(!encoded.windows(8).any(|w| w == native.to_le_bytes()), "no native handle on the wire");
        let decoded = decode_response(&encoded).expect("decode response");
        assert_eq!(&decoded, r);
    }

    assert!(decode_request(&[0, 1, 2]).is_err());
    assert!(decode_response(&[]).is_err());
}

#[test]
fn gpu_core_headless_and_auto_coexist_with_single_global_hal() {
    // 1. Explicit Headless backend before Auto must never lock Hal::global() to HEADLESS.
    let h1 = HalGpuBackend::new_headless();
    assert_eq!(h1.backend_name(), "hal-headless");
    let mut hd1 = h1
        .create_hal_device("https://headless-before.example", Web3dApi::WebGpu)
        .expect("headless device 1");
    assert!(hd1.is_headless());

    let src = hd1
        .create_buffer(GpuBufferDesc {
            size: 32,
            usage: GpuBufferUsage::STORAGE
                .union(GpuBufferUsage::COPY_DST)
                .union(GpuBufferUsage::COPY_SRC)
                .union(GpuBufferUsage::MAP_READ),
            label: None,
        })
        .expect("headless src");
    let dst = hd1
        .create_buffer(GpuBufferDesc {
            size: 32,
            usage: GpuBufferUsage::STORAGE
                .union(GpuBufferUsage::COPY_DST)
                .union(GpuBufferUsage::MAP_READ),
            label: None,
        })
        .expect("headless dst");
    let pat: Vec<u8> = (1u8..=16).collect();
    hd1.write_buffer(src, 4, &pat).expect("write headless src");
    hd1.submit(&[
        GpuCommand::CopyBufferToBuffer { src, src_offset: 4, dst, dst_offset: 8, size: 16 },
        GpuCommand::ClearBuffer { buffer: dst, offset: 12, size: 4 },
    ])
    .expect("headless copy+clear");
    let got = hd1.read_buffer(dst, 0, 32).expect("read headless dst");
    let mut expected = vec![0u8; 32];
    expected[8..24].copy_from_slice(&pat);
    expected[12..16].fill(0);
    assert_eq!(got, expected);

    // 2. Auto backend opens cleanly (and gets real GPU on GPU-equipped hosts) after Headless.
    let auto_backend = HalGpuBackend::new();
    let mut auto_dev = auto_backend
        .create_hal_device("https://auto-coexist.example", Web3dApi::WebGpu)
        .expect("auto device");
    let ab = auto_dev
        .create_buffer(GpuBufferDesc {
            size: 16,
            usage: GpuBufferUsage::STORAGE
                .union(GpuBufferUsage::COPY_DST)
                .union(GpuBufferUsage::MAP_READ),
            label: None,
        })
        .expect("auto buf");
    auto_dev.write_buffer(ab, 0, &[9, 8, 7, 6]).expect("write auto buf");

    // 3. Dropping an unused Auto backend (parked session) must not disturb an active Auto device.
    {
        let unused_auto = HalGpuBackend::new();
        assert_eq!(unused_auto.backend_name(), auto_backend.backend_name());
    }
    assert_eq!(auto_dev.read_buffer(ab, 0, 4).expect("read auto buf after parked drop"), vec![9, 8, 7, 6]);

    // 4. A second explicit Headless backend created after Auto still works cleanly.
    let h2 = HalGpuBackend::new_headless();
    assert_eq!(h2.backend_name(), "hal-headless");
    let mut hd2 = h2
        .create_hal_device("https://headless-after.example", Web3dApi::WebGl2)
        .expect("headless device 2");
    assert!(hd2.is_headless());
    let hb2 = hd2
        .create_buffer(GpuBufferDesc {
            size: 16,
            usage: GpuBufferUsage::VERTEX.union(GpuBufferUsage::MAP_READ),
            label: None,
        })
        .expect("headless buf 2");
    assert_eq!(hd2.read_buffer(hb2, 0, 16).expect("read headless buf 2"), vec![0u8; 16]);
}
