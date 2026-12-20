#![forbid(unsafe_code)]

//! WebGPU CTS wave-1 regressions for `makepad-web-gpu-core`, each run headless and, on a Metal
//! device, live:
//! - `compute_workgroup_limits_and_struct_storage_bindings`: `createComputePipeline` checks
//!   `@workgroup_size` against `maxComputeWorkgroupSize*` / `maxComputeInvocationsPerWorkgroup`;
//!   a kernel reading two read-only struct storage buffers (one buffer bound twice) writes the
//!   third (CTS `programmable,state_tracking`).
//! - `texture_to_buffer_copy_honours_row_pitch_mips_and_padding`: `copyTextureToBuffer` lays rows
//!   `bytesPerRow` apart, reads the mip it names and keeps the padding bytes.
//! - `cleared_depth_and_stencil_copy_out_by_aspect`: a cleared depth or stencil aspect of
//!   another mip and layer copies out as 16-bit or f32 depth, or stencil bytes (CTS `storeOp`,
//!   `clear_value`).
//! - `folded_abstract_constants_run_on_the_gpu`: the CTS's AbstractFloat / AbstractInt snippets
//!   and a module `const` array, folded at compile time, store the right words.
//! - `overrides_take_values_at_pipeline_creation`: a module whose overrides have no initializer
//!   compiles; the pipeline takes their values by name and by `@id` (CTS `overrides`).
//! - `bgra_target_reads_back_in_texel_order`: a cleared `bgra8unorm` texture copies out as
//!   B, G, R, A bytes (CTS `render_pipeline,overrides`, whose culled draws read the clear).
//! - `first_instance_reaches_instance_index`: `draw` / `drawIndexed` with a `firstInstance` and
//!   no instance buffer start `@builtin(instance_index)` there (CTS `render_bundle,two_bundles`).

use makepad_hal::types::dialect as hal_dialect;
use makepad_web_gpu_core::{HalGpuBackend, HalGpuDevice};
use makepad_web_types::{
    GpuBufferDesc, GpuBufferId, GpuBufferUsage, GpuCommand, GpuComputePassCmd, GpuComputePipelineDesc, GpuDevice,
    GpuColorAttachment, GpuColorTargetState, GpuCullMode, GpuDepthStencilAttachment, GpuError, GpuFrontFace, GpuIndexFormat, GpuLoadOp,
    GpuPrimitiveTopology, GpuRenderPassCmd, GpuRenderPipelineDesc, GpuRenderTarget, GpuResourceBinding, GpuStoreOp,
    GpuTexDataLayout, ReadbackTarget, GpuTextureAspect, GpuTextureCopyEndpoint, GpuTextureCopyOp,
    GpuTextureDesc, GpuTextureFormat, GpuTextureUsage, GpuTextureWriteDst, Web3dApi,
};

fn words(bytes: &[u8]) -> Vec<u32> {
    bytes.chunks_exact(4).map(|c| u32::from_le_bytes([c[0], c[1], c[2], c[3]])).collect()
}

fn devices(origin: &str) -> Vec<(bool, HalGpuDevice)> {
    let mut out = vec![(false, HalGpuBackend::new_headless().create_hal_device(origin, Web3dApi::WebGpu).expect("headless device"))];
    let live = HalGpuBackend::new().create_hal_device(origin, Web3dApi::WebGpu).expect("live device");
    if live.hal_dialect() == hal_dialect::MSL {
        out.push((true, live));
    }
    out
}

fn buffer(dev: &mut HalGpuDevice, len: u64, fill: u8) -> GpuBufferId {
    let usage = GpuBufferUsage::STORAGE.union(GpuBufferUsage::COPY_SRC).union(GpuBufferUsage::COPY_DST).union(GpuBufferUsage::MAP_READ);
    let id = dev.create_buffer(GpuBufferDesc { size: len, usage, label: None }).expect("create buffer");
    dev.write_buffer(id, 0, &vec![fill; len as usize]).expect("fill buffer");
    id
}

fn storage(group: u32, buffer: GpuBufferId, read_only: bool) -> GpuResourceBinding {
    GpuResourceBinding::StorageBuffer { group, binding: 0, buffer, offset: 0, size: None, read_only }
}

fn compute_pipeline(dev: &mut HalGpuDevice, src: &str) -> Result<makepad_web_types::GpuComputePipelineId, GpuError> {
    let (shader, _) = dev.compile_wgsl_module(src)?;
    dev.create_compute_pipeline(GpuComputePipelineDesc { shader, entry_point: "main".into(), constants: Vec::new(), label: None })
}

fn dispatch(dev: &mut HalGpuDevice, src: &str, bindings: Vec<GpuResourceBinding>) {
    let pipe = compute_pipeline(dev, src).expect("create compute pipeline");
    dev.submit(&[GpuCommand::ComputePass {
        label: None,
        commands: vec![
            GpuComputePassCmd::SetPipeline(pipe),
            GpuComputePassCmd::SetBindings(bindings),
            GpuComputePassCmd::DispatchWorkgroups { x: 1, y: 1, z: 1 },
        ],
    }])
    .expect("dispatch");
}

const STATE_TRACKING: &str = r#"
struct Data { value: i32 };
@group(0) @binding(0) var<storage> a: Data;
@group(1) @binding(0) var<storage> b: Data;
@group(2) @binding(0) var<storage, read_write> out: Data;
@compute @workgroup_size(1) fn main() {
    out.value = a.value - b.value;
    return;
}
"#;

#[test]
fn compute_workgroup_limits_and_struct_storage_bindings() {
    for (live, mut dev) in devices("https://cts-w1-compute.example") {
        let wg = |x: &str| format!("@compute @workgroup_size({x}) fn main() {{}}");
        let err = |dev: &mut HalGpuDevice, x: &str| match compute_pipeline(dev, &wg(x)) {
            Err(GpuError::Validation(m)) => m,
            other => panic!("@workgroup_size({x}) must fail pipeline creation, got {other:?}"),
        };
        assert!(err(&mut dev, "257").contains("maxComputeWorkgroupSizeX"), "x over 256");
        assert!(err(&mut dev, "1, 1, 65").contains("maxComputeWorkgroupSizeZ"), "z over 64");
        assert!(err(&mut dev, "16, 16, 2").contains("maxComputeInvocationsPerWorkgroup"), "512 invocations over 256");
        compute_pipeline(&mut dev, &wg("256")).expect("256 x 1 x 1 is within every limit");
        compute_pipeline(&mut dev, &wg("16, 16")).expect("16 x 16 is exactly 256 invocations");
        if !live {
            continue;
        }
        let (a, b, out) = (buffer(&mut dev, 4, 0), buffer(&mut dev, 4, 0), buffer(&mut dev, 4, 0));
        let staging = dev
            .create_buffer(GpuBufferDesc { size: 4, usage: GpuBufferUsage::MAP_READ.union(GpuBufferUsage::COPY_DST), label: None })
            .expect("create staging buffer");
        // The CTS reads `out` through a copy into a mappable buffer: the copy must take what
        // the kernel wrote, not the bytes `out` was created with.
        let read_out = |dev: &mut HalGpuDevice| {
            dev.copy_buffer(out, 0, staging, 0, 4).expect("copy out");
            words(&dev.read_buffer(staging, 0, 4).unwrap())
        };
        dev.write_buffer(a, 0, &3i32.to_le_bytes()).unwrap();
        dev.write_buffer(b, 0, &2i32.to_le_bytes()).unwrap();
        dev.write_buffer(out, 0, &0i32.to_le_bytes()).unwrap();
        dispatch(&mut dev, STATE_TRACKING, vec![storage(0, a, true), storage(1, b, true), storage(2, out, false)]);
        assert_eq!(read_out(&mut dev), [1], "out = a - b from two read-only struct buffers");
        dev.write_buffer(out, 0, &1i32.to_le_bytes()).unwrap();
        dispatch(&mut dev, STATE_TRACKING, vec![storage(0, a, true), storage(1, a, true), storage(2, out, false)]);
        assert_eq!(read_out(&mut dev), [0], "one buffer bound at two groups: a - a");
    }
}

#[test]
fn texture_to_buffer_copy_honours_row_pitch_mips_and_padding() {
    for (live, mut dev) in devices("https://cts-w1-copy.example") {
        let usage = GpuTextureUsage::COPY_SRC.union(GpuTextureUsage::COPY_DST).union(GpuTextureUsage::TEXTURE_BINDING);
        let tex = dev
            .create_texture(GpuTextureDesc { width: 4, height: 4, mip_level_count: 2, format: GpuTextureFormat::Rgba8Unorm, usage, ..Default::default() })
            .expect("create texture");
        // Texel (x, y) of mip m holds [x, y, m, 0xA0].
        for m in 0..2u32 {
            let n = 4 >> m;
            let data: Vec<u8> = (0..n * n).flat_map(|i| [(i % n) as u8, (i / n) as u8, m as u8, 0xA0]).collect();
            dev.write_texture(
                GpuTextureWriteDst { texture: tex, mip_level: m, origin: [0, 0, 0], aspect: GpuTextureAspect::All },
                &data,
                GpuTexDataLayout { offset: 0, bytes_per_row: Some(n * 4), rows_per_image: None, width: n, height: n, depth_or_array_layers: 1, flip_y: false, premultiply_alpha: false },
            )
            .expect("write texture");
        }
        let copy = |dev: &mut HalGpuDevice, mip: u32, dst: GpuBufferId, offset: u64, n: u32| {
            dev.copy_texture(GpuTextureCopyOp {
                src: GpuTextureCopyEndpoint::Texture { texture: tex, mip_level: mip, origin: [0, 0, 0], aspect: GpuTextureAspect::All },
                dst: GpuTextureCopyEndpoint::Buffer { buffer: dst, offset, bytes_per_row: Some(256), rows_per_image: Some(n) },
                extent: [n, n, 1],
                linear_filter: false,
            })
        };
        let dst = buffer(&mut dev, 1024, 0xEE);
        copy(&mut dev, 0, dst, 0, 4).expect("copy mip 0");
        let mip1 = buffer(&mut dev, 512, 0xEE);
        copy(&mut dev, 1, mip1, 8, 2).expect("copy mip 1 at offset 8");
        if !live {
            continue;
        }
        let got = dev.read_buffer(dst, 0, 1024).unwrap();
        for y in 0..4usize {
            assert_eq!(&got[y * 256..y * 256 + 16], &[0, y as u8, 0, 0xA0, 1, y as u8, 0, 0xA0, 2, y as u8, 0, 0xA0, 3, y as u8, 0, 0xA0], "row {y} starts at y * bytesPerRow");
            assert!(got[y * 256 + 16..(y + 1) * 256].iter().all(|b| *b == 0xEE), "row {y}'s padding keeps its bytes");
        }
        let got = dev.read_buffer(mip1, 0, 512).unwrap();
        assert_eq!(&got[..8], &[0xEE; 8], "bytes before the copy offset are kept");
        assert_eq!(&got[8..16], &[0, 0, 1, 0xA0, 1, 0, 1, 0xA0], "mip 1 row 0");
        assert_eq!(&got[264..272], &[0, 1, 1, 0xA0, 1, 1, 1, 0xA0], "mip 1 row 1, 256 bytes on");
    }
}

#[test]
fn cleared_depth_and_stencil_copy_out_by_aspect() {
    for (live, mut dev) in devices("https://cts-w3-depth-copy.example") {
        let quarter = 0.25f32.to_le_bytes().to_vec();
        // (format, depth clear, aspect, the bytes per texel the copy reads), from mip 1 of layer 1
        for (format, depth, aspect, want) in [
            (GpuTextureFormat::Depth16Unorm, 1.0, GpuTextureAspect::All, vec![0xFF, 0xFF]),
            (GpuTextureFormat::Depth32Float, 0.25, GpuTextureAspect::DepthOnly, quarter.clone()),
            (GpuTextureFormat::Stencil8, 0.0, GpuTextureAspect::All, vec![7]),
            (GpuTextureFormat::Depth24PlusStencil8, 0.25, GpuTextureAspect::StencilOnly, vec![7]),
            (GpuTextureFormat::Depth32FloatStencil8, 0.25, GpuTextureAspect::StencilOnly, vec![7]),
            (GpuTextureFormat::Depth32FloatStencil8, 0.25, GpuTextureAspect::DepthOnly, quarter),
        ] {
            let usage = GpuTextureUsage::RENDER_ATTACHMENT.union(GpuTextureUsage::COPY_SRC);
            let ds = dev
                .create_texture(GpuTextureDesc { width: 4, height: 4, depth_or_array_layers: 2, mip_level_count: 2, format, usage, ..Default::default() })
                .expect("create depth-stencil");
            let (d, s) = (format.has_depth(), format.has_stencil());
            dev.submit(&[GpuCommand::RenderPass {
                label: None,
                color_attachments: Vec::new(),
                depth_stencil_attachment: Some(GpuDepthStencilAttachment {
                    target: GpuRenderTarget::Texture { texture: ds, mip_level: 1, array_layer: 1 },
                    depth_load_op: d.then_some(GpuLoadOp::Clear(depth)),
                    depth_store_op: d.then_some(GpuStoreOp::Store),
                    depth_read_only: false,
                    stencil_load_op: s.then_some(GpuLoadOp::Clear(7)),
                    stencil_store_op: s.then_some(GpuStoreOp::Store),
                    stencil_read_only: false,
                }),
                commands: Vec::new(),
            }])
            .expect("clear pass");
            let out = buffer(&mut dev, 512, 0xEE);
            let copy = |dev: &mut HalGpuDevice, aspect| dev.copy_texture(GpuTextureCopyOp {
                src: GpuTextureCopyEndpoint::Texture { texture: ds, mip_level: 1, origin: [0, 0, 1], aspect },
                dst: GpuTextureCopyEndpoint::Buffer { buffer: out, offset: 0, bytes_per_row: Some(256), rows_per_image: None },
                extent: [2, 2, 1],
                linear_filter: false,
            });
            copy(&mut dev, aspect).unwrap_or_else(|e| panic!("copy {format:?} {aspect:?}: {e:?}"));
            if live {
                let got = dev.read_buffer(out, 0, 512).unwrap();
                for y in 0..2 {
                    let row = &got[y * 256..y * 256 + 2 * want.len()];
                    assert_eq!(row, want.repeat(2), "{format:?} {aspect:?} row {y}");
                }
            }
        }
    }
}

/// The CTS's `abstractFloatSnippet` (3.75 = 0x400E0000_00000000), `abstractIntSnippet`
/// (abs(i64::MIN) = 0x80000000_00000000), an AbstractInt comparison beyond 32 bits, and a module
/// `const` array read by a loop.
const FOLDED: &str = r#"
struct W { low: u32, high: u32 };
@group(0) @binding(0) var<storage, read_write> outputs: array<W, 5>;
const values = array(abs(5u), max(3u, 2u), 7u);
@compute @workgroup_size(1)
fn main() {
  {
    const kExponentBias = 1022;
    const subnormal_or_zero : bool = ((1.5) + (2.25) <= 2.2250738585072009e-308) && ((1.5) + (2.25) >= -2.2250738585072009e-308);
    const sign_bit : u32 = select(0, 0x80000000, (1.5) + (2.25) < 0);
    const f = frexp(abs((1.5) + (2.25)));
    const f_fract = select(f.fract, 0, subnormal_or_zero);
    const f_exp = select(f.exp, -kExponentBias, subnormal_or_zero);
    const exponent_bits : u32 = (f_exp + kExponentBias) << 20;
    const high_mantissa = ldexp(f_fract, 21);
    const high_mantissa_bits : u32 = u32(ldexp(f_fract, 21)) & 0x000fffff;
    const low_mantissa = f_fract - ldexp(floor(high_mantissa), -21);
    const low_mantissa_bits = u32(ldexp(low_mantissa, 53));
    outputs[0].high = sign_bit | exponent_bits | high_mantissa_bits;
    outputs[0].low = low_mantissa_bits;
  }
  outputs[1].high = bitcast<u32>(i32(abs(-9223372036854775807 - 1) >> 32)) & 0xFFFFFFFF;
  outputs[1].low = bitcast<u32>((abs(-9223372036854775807 - 1) & 0x7FFFFFFF)) | (abs(-9223372036854775807 - 1) & (1 << 31));
  outputs[2].low = select(0u, 1u, (-1) == 4611686018427387903);
  outputs[2].high = select(0u, 1u, 4611686018427387903 < 9223372036854775807);
  for (var i = 0u; i < 3; i++) {
    outputs[3 + i / 2].low = select(outputs[3 + i / 2].low, values[i], i % 2 == 0);
    outputs[3 + i / 2].high = select(outputs[3 + i / 2].high, values[i], i % 2 == 1);
  }
}
"#;

#[test]
fn folded_abstract_constants_run_on_the_gpu() {
    for (live, mut dev) in devices("https://cts-w1-fold.example") {
        let out = buffer(&mut dev, 40, 0);
        dispatch(&mut dev, FOLDED, vec![storage(0, out, false)]);
        if !live {
            continue;
        }
        let w = words(&dev.read_buffer(out, 0, 40).unwrap());
        assert_eq!(w[..2], [0, 0x400E_0000], "1.5 + 2.25 as f64 words [low, high]");
        assert_eq!(w[2..4], [0, 0x8000_0000], "abs(i64::MIN) as i64 words [low, high]");
        assert_eq!(w[4..6], [0, 1], "(-1) == 2^62 - 1 is false; 2^62 - 1 < 2^63 - 1 is true");
        assert_eq!(w[6..9], [5, 3, 7], "the module const array, indexed by the loop");
    }
}

const OVERRIDES: &str = r#"
@group(0) @binding(0) var<storage, read_write> out: array<u32, 4>;
override c0: bool;
override c1: f32;
@id(7) override c2: i32;
override c3: u32 = 30u;
@compute @workgroup_size(1) fn main() {
    out[0] = select(0u, 1u, c0);
    out[1] = u32(c1 * 2.0);
    out[2] = bitcast<u32>(c2);
    out[3] = c3;
}
"#;

#[test]
fn overrides_take_values_at_pipeline_creation() {
    for (live, mut dev) in devices("https://cts-w1-overrides.example") {
        let (shader, _) = dev.compile_wgsl_module(OVERRIDES).expect("overrides without initializers are set per pipeline");
        let pipeline = |dev: &mut HalGpuDevice, constants: &[(&str, f64)]| {
            let constants = constants.iter().map(|(k, v)| (k.to_string(), *v)).collect();
            dev.create_compute_pipeline(GpuComputePipelineDesc { shader, entry_point: "main".into(), constants, label: None })
        };
        match pipeline(&mut dev, &[]) {
            Err(GpuError::Validation(m)) => assert!(m.contains("no initializer"), "unset c0: {m}"),
            other => panic!("a pipeline leaving c0 unset must fail, got {other:?}"),
        }
        let pipe = pipeline(&mut dev, &[("c0", 1.0), ("c1", 5.5), ("7", -4.0)]).expect("c0, c1 by name, c2 by @id");
        let out = buffer(&mut dev, 16, 0);
        dev.submit(&[GpuCommand::ComputePass {
            label: None,
            commands: vec![
                GpuComputePassCmd::SetPipeline(pipe),
                GpuComputePassCmd::SetBindings(vec![storage(0, out, false)]),
                GpuComputePassCmd::DispatchWorkgroups { x: 1, y: 1, z: 1 },
            ],
        }])
        .expect("dispatch");
        if live {
            let w = words(&dev.read_buffer(out, 0, 16).unwrap());
            assert_eq!(w, [1, 11, (-4i32) as u32, 30], "c0 true, c1 5.5 * 2, c2 -4 by @id(7), c3 its default");
        }
    }
}

#[test]
fn bgra_target_reads_back_in_texel_order() {
    for (live, mut dev) in devices("https://cts-w1-bgra.example") {
        let usage = GpuTextureUsage::RENDER_ATTACHMENT.union(GpuTextureUsage::COPY_SRC);
        let tex = dev
            .create_texture(GpuTextureDesc { width: 1, height: 1, format: GpuTextureFormat::Bgra8Unorm, usage, ..Default::default() })
            .expect("create bgra texture");
        dev.submit(&[GpuCommand::RenderPass {
            label: None,
            color_attachments: vec![GpuColorAttachment {
                view_format: None,
                target: GpuRenderTarget::Texture { texture: tex, mip_level: 0, array_layer: 0 },
                resolve_target: None,
                load_op: GpuLoadOp::Clear([0.2, 0.4, 0.6, 0.8]),
                store_op: GpuStoreOp::Store,
            }],
            depth_stencil_attachment: None,
            commands: Vec::new(),
        }])
        .expect("clear pass");
        let dst = buffer(&mut dev, 256, 0xEE);
        dev.copy_texture(GpuTextureCopyOp {
            src: GpuTextureCopyEndpoint::Texture { texture: tex, mip_level: 0, origin: [0, 0, 0], aspect: GpuTextureAspect::All },
            dst: GpuTextureCopyEndpoint::Buffer { buffer: dst, offset: 0, bytes_per_row: Some(256), rows_per_image: None },
            extent: [1, 1, 1],
            linear_filter: false,
        })
        .expect("copy texture to buffer");
        if live {
            assert_eq!(dev.read_buffer(dst, 0, 4).unwrap(), [0x99, 0x66, 0x33, 0xCC], "B, G, R, A of the clear colour");
        }
    }
}

const INSTANCE_RED: &str = r#"
struct V { @builtin(position) pos: vec4f, @location(0) @interpolate(flat) inst: u32 };
@vertex fn vs(@builtin(vertex_index) vi: u32, @builtin(instance_index) inst: u32) -> V {
    return V(vec4f(f32(i32(vi & 1u) * 4 - 1), f32(i32(vi >> 1u) * 4 - 1), 0.0, 1.0), inst);
}
@fragment fn fs(v: V) -> @location(0) vec4f { return vec4f(f32(v.inst) / 255.0, 0.0, 0.0, 1.0); }
"#;

#[test]
fn first_instance_reaches_instance_index() {
    for (live, mut dev) in devices("https://cts-w1-instance.example") {
        let (shader, _) = dev.compile_wgsl_module(INSTANCE_RED).expect("compile instance shader");
        let pipe = dev
            .create_render_pipeline(GpuRenderPipelineDesc {
                shader,
                fragment_shader: None,
                vertex_entry: "vs".into(),
                fragment_entry: Some("fs".into()),
                vertex_constants: Vec::new(),
                fragment_constants: Vec::new(),
                vertex_buffers: Vec::new(),
                topology: GpuPrimitiveTopology::TriangleList,
                strip_index_format: None,
                front_face: GpuFrontFace::Ccw,
                cull_mode: GpuCullMode::None,
                unclipped_depth: false,
                depth_stencil: None,
                color_targets: vec![Some(GpuColorTargetState { format: GpuTextureFormat::Rgba8Unorm, ..GpuColorTargetState::default() })],
                sample_count: 1,
                sample_mask: u32::MAX,
                alpha_to_coverage: false,
                is_webgl: false,
                depth_slots: 0,
                label: None,
            })
            .expect("create render pipeline");
        let index_usage = GpuBufferUsage::INDEX.union(GpuBufferUsage::COPY_DST);
        let indices = dev.create_buffer(GpuBufferDesc { size: 8, usage: index_usage, label: None }).expect("index buffer");
        dev.write_buffer(indices, 0, &[0, 0, 1, 0, 2, 0, 0, 0]).unwrap();
        let usage = GpuTextureUsage::RENDER_ATTACHMENT.union(GpuTextureUsage::COPY_SRC);
        let draws = [
            GpuRenderPassCmd::Draw { vertex_count: 3, instance_count: 1, first_vertex: 0, first_instance: 3 },
            GpuRenderPassCmd::DrawIndexed { index_count: 3, instance_count: 1, first_index: 0, base_vertex: 0, first_instance: 5 },
        ];
        for (draw, want) in draws.into_iter().zip([3u8, 5]) {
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
                depth_stencil_attachment: None,
                commands: vec![
                    GpuRenderPassCmd::SetPipeline(pipe),
                    GpuRenderPassCmd::SetIndexBuffer { buffer: indices, format: GpuIndexFormat::Uint16, offset: 0, size: None },
                    draw.clone(),
                ],
            }])
            .expect("draw pass");
            if live {
                let px = dev.readback_texture(ReadbackTarget::Texture { id: tex, mip_level: 0, array_layer: 0 }, [0, 0, 1, 1]).unwrap();
                assert_eq!(px, [want, 0, 0, 255], "{draw:?}: instance_index starts at firstInstance");
            }
        }
    }
}

#[test]
fn volume_copies_keep_slices_distinct_as_mip_depth_shrinks() {
    let mut dev = HalGpuBackend::new().create_hal_device("https://volume.example", Web3dApi::WebGpu).unwrap();
    let usage = GpuTextureUsage::COPY_SRC.union(GpuTextureUsage::COPY_DST);
    let tex = dev.create_texture(GpuTextureDesc {
        width: 2, height: 2, depth_or_array_layers: 8, mip_level_count: 4, usage,
        dimension: makepad_web_types::GpuTextureDimension::D3, ..Default::default()
    }).unwrap();
    let aspect = GpuTextureAspect::All;
    dev.write_texture(GpuTextureWriteDst { texture: tex, mip_level: 0, origin: [1, 0, 6], aspect },
        &[25, 50, 75, 100], GpuTexDataLayout {
            offset: 0, bytes_per_row: Some(4), rows_per_image: None, width: 1, height: 1,
            depth_or_array_layers: 1, flip_y: false, premultiply_alpha: false,
        }).unwrap();
    let copy = |dst_slice| GpuTextureCopyOp {
        src: GpuTextureCopyEndpoint::Texture { texture: tex, mip_level: 0, origin: [1, 0, 6], aspect },
        dst: GpuTextureCopyEndpoint::Texture { texture: tex, mip_level: 2, origin: [0, 0, dst_slice], aspect },
        extent: [1, 1, 1], linear_filter: false,
    };
    assert!(matches!(dev.copy_texture(copy(2)), Err(GpuError::Validation(_))));
    dev.copy_texture(copy(1)).unwrap();
    if matches!(dev.hal_dialect(), hal_dialect::MSL | hal_dialect::SPIRV) {
        let target = |array_layer| ReadbackTarget::Texture { id: tex, mip_level: 2, array_layer };
        assert_eq!(dev.readback_texture(target(0), [0, 0, 1, 1]).unwrap(), [0; 4]);
        assert_eq!(dev.readback_texture(target(1), [0, 0, 1, 1]).unwrap(), [25, 50, 75, 100]);
    }
    if dev.hal_dialect() == hal_dialect::SPIRV {
        dev.generate_mipmaps(tex).unwrap();
        let target = |array_layer| ReadbackTarget::Texture { id: tex, mip_level: 1, array_layer };
        assert_eq!(dev.readback_texture(target(0), [0, 0, 1, 1]).unwrap(), [0; 4]);
        assert_eq!(dev.readback_texture(target(3), [0, 0, 1, 1]).unwrap(), [3, 6, 9, 13]);
    }
    dev.destroy_texture(tex);
}
