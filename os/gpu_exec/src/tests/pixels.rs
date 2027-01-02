//! What the software queue writes: every check reads texels back.

use super::*;
use std::sync::atomic::AtomicBool;
use std::time::Duration;

const SIZE: u32 = 8;
const RED: [f32; 4] = [1., 0., 0., 1.];
const GREEN: [f32; 4] = [0., 1., 0., 1.];
const BLUE: [f32; 4] = [0., 0., 1., 1.];

#[derive(Clone, Copy)]
enum Paint {
    /// The push constant.
    Solid,
    /// The interpolated clip position.
    Position,
    /// The texture at gl_FragCoord.xy * push.xy.
    Texture,
}

/// Every vertex is a clip position.
fn position_shader() -> Vec<u32> {
    let mut b = SpvBuilder::new();
    let f = b.type_f32();
    let v = b.type_vector(f, 4);
    let input = b.type_pointer(SC_INPUT, v);
    let output = b.type_pointer(SC_OUTPUT, v);
    let from = b.global_variable(input, SC_INPUT, 0);
    let position = b.global_variable(output, SC_OUTPUT, 0);
    let varying = b.global_variable(output, SC_OUTPUT, 0);
    b.decorate(from, DECO_LOCATION, &[0]);
    b.decorate(position, DECO_BUILT_IN, &[BUILTIN_POSITION]);
    b.decorate(varying, DECO_LOCATION, &[0]);
    begin_stage(&mut b, EXEC_MODEL_VERTEX, &[from, position, varying]);
    let value = b.id();
    spv_inst(&mut b.functions, OP_LOAD, &[v, value, from]);
    spv_inst(&mut b.functions, OP_STORE, &[position, value]);
    spv_inst(&mut b.functions, OP_STORE, &[varying, value]);
    finish_shader(b)
}

fn paint_shader(paint: Paint) -> Vec<u32> {
    let mut b = SpvBuilder::new();
    let f = b.type_f32();
    let v = b.type_vector(f, 4);
    let v2 = b.type_vector(f, 2);
    let input = b.type_pointer(SC_INPUT, v);
    let output = b.type_pointer(SC_OUTPUT, v);
    let from = b.global_variable(input, SC_INPUT, 0);
    match paint {
        Paint::Position => b.decorate(from, DECO_LOCATION, &[0]),
        Paint::Solid | Paint::Texture => b.decorate(from, DECO_BUILT_IN, &[BUILTIN_FRAG_COORD]),
    }
    let out = b.global_variable(output, SC_OUTPUT, 0);
    b.decorate(out, DECO_LOCATION, &[0]);
    let push = block_variable(&mut b, SC_PUSH_CONSTANT, &[(v, 0)], 0);
    let image = b.type_image(f, DIM_2D, false, false);
    let combined = b.type_sampled_image(image);
    let texture = matches!(paint, Paint::Texture).then(|| {
        let ptr = b.type_pointer(SC_UNIFORM_CONSTANT, combined);
        let texture = b.global_variable(ptr, SC_UNIFORM_CONSTANT, 0);
        b.decorate(texture, DECO_DESCRIPTOR_SET, &[0]);
        b.decorate(texture, DECO_BINDING, &[0]);
        texture
    });
    begin_stage(&mut b, EXEC_MODEL_FRAGMENT, &[from, out]);
    let ptr = b.type_pointer(SC_PUSH_CONSTANT, v);
    let zero = b.const_u32(0);
    let (field, constant, varying) = (b.id(), b.id(), b.id());
    spv_inst(&mut b.functions, OP_ACCESS_CHAIN, &[ptr, field, push, zero]);
    spv_inst(&mut b.functions, OP_LOAD, &[v, constant, field]);
    spv_inst(&mut b.functions, OP_LOAD, &[v, varying, from]);
    let color = match (paint, texture) {
        (Paint::Texture, Some(texture)) => {
            let (scaled, uv, handle, color) = (b.id(), b.id(), b.id(), b.id());
            spv_inst(&mut b.functions, OP_F_MUL, &[v, scaled, varying, constant]);
            spv_inst(&mut b.functions, OP_VECTOR_SHUFFLE, &[v2, uv, scaled, scaled, 0, 1]);
            spv_inst(&mut b.functions, OP_LOAD, &[combined, handle, texture]);
            spv_inst(&mut b.functions, OP_IMAGE_SAMPLE_IMPLICIT_LOD, &[v, color, handle, uv]);
            color
        }
        (Paint::Position, _) => varying,
        _ => constant,
    };
    spv_inst(&mut b.functions, OP_STORE, &[out, color]);
    finish_shader(b)
}

#[derive(Clone, Copy)]
struct Image {
    handle: Handle,
    offset: u64,
    format: ImageFormat,
    samples: Samples,
}

struct Rig {
    e: Exec,
    mem: Handle,
    used: u64,
    set: Handle,
    base: GraphicsPipelineDesc,
}

impl Rig {
    fn new(paint: Paint) -> Self {
        let mut e = executor(1 << 18);
        let mem = e.allocate_memory(1 << 18, 256, Placement::HostVisible).unwrap();
        let textures = set_layout(&mut e, DescriptorType::CombinedImageSampler);
        let set = e.allocate_descriptor_set(textures).unwrap();
        let base = GraphicsPipelineDesc {
            vertex_module: e.create_shader_module(&position_shader()).unwrap(), vertex_entry: "main".into(),
            fragment_module: e.create_shader_module(&paint_shader(paint)).unwrap(), fragment_entry: "main".into(),
            layout: e.create_pipeline_layout(&[textures], Some(PushRange { offset: 0, size: 16 })).unwrap(),
            vertex_layout: DrawVertexLayout { vertex_words: 4, instance_words: 0, attrs: vec![
                VertexAttr { location: 0, step: VertexStep::Vertex, word_offset: 0, words: 4 },
            ] },
            cull: Cull::None, front_ccw: true, depth_test: false, depth_write: false, depth_compare: CompareOp::Less,
            blend: Blend::Replace, samples: Samples::One, alpha_to_coverage: false,
        };
        Self { e, mem, used: 0, set, base }
    }

    fn take(&mut self, len: u64) -> u64 {
        let at = self.used;
        self.used = (at + len).next_multiple_of(256);
        at
    }

    fn image(&mut self, format: ImageFormat, samples: Samples) -> Image { self.sized(SIZE, SIZE, format, samples) }

    fn sized(&mut self, width: u32, height: u32, format: ImageFormat, samples: Samples) -> Image {
        let usage = if format.is_depth() { ImageUsage::DEPTH_ATTACHMENT } else { ImageUsage::COLOR_ATTACHMENT }
            | ImageUsage::TRANSFER_SRC | ImageUsage::TRANSFER_DST
            | if samples == Samples::One && !format.is_depth() { ImageUsage::SAMPLED } else { ImageUsage::TRANSFER_SRC };
        let handle = self.e.create_image(ImageCreateInfo { width, height, format, row_pitch: Some(256), usage, samples }).unwrap();
        let offset = self.take(256 * u64::from(height));
        self.e.bind_image_memory(handle, self.mem, offset).unwrap();
        Image { handle, offset, format, samples }
    }

    fn pipeline(&mut self, change: impl FnOnce(&mut GraphicsPipelineDesc)) -> Handle {
        let mut desc = self.base.clone();
        change(&mut desc);
        self.e.create_graphics_pipeline(desc).unwrap()
    }

    fn vertices(&mut self, vertices: &[[f32; 4]]) -> Handle {
        let bytes: Vec<u8> = vertices.as_flattened().iter().flat_map(|v| v.to_le_bytes()).collect();
        let at = self.take(bytes.len() as u64);
        self.e.write_memory(self.mem, at, &bytes).unwrap();
        buffer(&mut self.e, self.mem, at, bytes.len() as u64, BufferUsage::VERTEX)
    }

    /// A triangle that covers the whole target at depth `z`.
    fn full(&mut self, z: f32) -> Handle { self.vertices(&[[-1., -1., z, 1.], [3., -1., z, 1.], [-1., 3., z, 1.]]) }

    fn begin(&mut self, color: Image, depth: Option<Image>, clear: Clear, resolve: Option<Resolve<Handle>>) -> Handle {
        let cmd = recording(&mut self.e);
        self.e.begin_resolve_pass(cmd, color.handle, depth.map(|d| d.handle), clear, resolve).unwrap();
        self.e.set_viewport(cmd, [0., 0., SIZE as f32, SIZE as f32, 0., 1.]).unwrap();
        cmd
    }

    fn draw(&mut self, cmd: Handle, pipeline: Handle, vertices: Handle, count: u32, scissor: [u32; 4], push: [f32; 4]) {
        let e = &mut self.e;
        e.bind_graphics_pipeline(cmd, pipeline).unwrap();
        e.bind_descriptor_sets(cmd, 0, &[self.set], &[]).unwrap();
        e.bind_vertex_buffers(cmd, 0, &[(vertices, 0, 16)]).unwrap();
        e.set_scissor(cmd, scissor).unwrap();
        e.push_constants(cmd, 0, push.map(f32::to_le_bytes).as_flattened()).unwrap();
        e.draw(cmd, count, 1, 0, 0).unwrap();
    }

    fn submit(&mut self, cmd: Handle) {
        self.e.end(cmd).unwrap();
        assert!(matches!(self.e.submit(&[cmd], None), Ok(SubmitOutcome::Submitted(_))));
    }

    fn finish(&mut self, cmd: Handle) {
        self.e.end_render_pass(cmd).unwrap();
        self.submit(cmd);
    }

    fn bytes<const N: usize>(&self, image: Image, x: u32, y: u32, sample: u32) -> [u8; N] {
        assert_eq!(N, image.format.bytes_per_texel() as usize);
        let mut texel = [0; N];
        let at = u64::from(y) * 256 + u64::from(x * image.samples.count() + sample) * N as u64;
        self.e.read_memory(self.mem, image.offset + at, &mut texel).unwrap();
        texel
    }

    fn half(&self, image: Image, x: u32, y: u32) -> [f32; 4] { image.format.decode(&self.bytes::<8>(image, x, y, 0)) }

    fn depth(&self, image: Image, x: u32, y: u32, sample: u32) -> f32 {
        f32::from_le_bytes(self.bytes(image, x, y, sample))
    }
}

const ALL: [u32; 4] = [0, 0, SIZE, SIZE];

fn clear(color: [f32; 4], depth: Option<f32>) -> Clear { Clear { color: Some(color), depth } }

#[test]
fn every_compare_op_orders_nearer_equal_and_farther_draws() {
    use CompareOp::*;
    let mut rig = Rig::new(Paint::Solid);
    let color = rig.image(ImageFormat::Rgba8, Samples::One);
    let depth = rig.image(ImageFormat::D32F, Samples::One);
    let planes = [0.25, 0.5, 0.75].map(|z| (z, rig.full(z)));
    for (op, passes) in [
        (Never, [false; 3]), (Less, [true, false, false]), (Equal, [false, true, false]),
        (LessOrEqual, [true, true, false]), (Greater, [false, false, true]), (NotEqual, [true, false, true]),
        (GreaterOrEqual, [false, true, true]), (Always, [true; 3]),
    ] {
        for write in [true, false] {
            let pipeline = rig.pipeline(|d| (d.depth_test, d.depth_write, d.depth_compare) = (true, write, op));
            let cmd = rig.begin(color, Some(depth), clear(BLUE, Some(0.5)), None);
            for (x, (_, plane)) in planes.iter().enumerate() {
                rig.draw(cmd, pipeline, *plane, 3, [2 * x as u32, 0, 2, SIZE], RED);
            }
            rig.finish(cmd);
            for (x, (z, _)) in planes.iter().enumerate() {
                let at = 2 * x as u32 + 1;
                assert_eq!(rig.bytes(color, at, 5, 0), if passes[x] { [255, 0, 0, 255] } else { [0, 0, 255, 255] }, "{op:?} {z}");
                assert_eq!(rig.depth(depth, at, 5, 0), if passes[x] && write { *z } else { 0.5 }, "{op:?} {z}");
            }
        }
    }
}

#[test]
fn reversed_depth_keeps_the_nearest_draw_and_redraws_equal_depth() {
    let mut rig = Rig::new(Paint::Solid);
    let color = rig.image(ImageFormat::Rgba8, Samples::One);
    let depth = rig.image(ImageFormat::D32F, Samples::One);
    let [far, near, middle] = [0.25, 0.75, 0.5].map(|z| rig.full(z));
    for (op, last) in [(CompareOp::GreaterOrEqual, [0, 0, 255, 255]), (CompareOp::Greater, [0, 255, 0, 255])] {
        let pipeline = rig.pipeline(|d| (d.depth_test, d.depth_write, d.depth_compare) = (true, true, op));
        let cmd = rig.begin(color, Some(depth), clear([0.; 4], Some(0.)), None);
        for (plane, paint) in [(far, RED), (near, GREEN), (near, BLUE), (middle, RED)] { rig.draw(cmd, pipeline, plane, 3, ALL, paint); }
        rig.finish(cmd);
        assert_eq!(rig.bytes(color, 3, 3, 0), last, "{op:?}");
        assert_eq!(rig.depth(depth, 3, 3, 0), 0.75);
    }
}

#[test]
fn half_float_targets_keep_range_sign_and_subnormals_through_readback() {
    let mut rig = Rig::new(Paint::Solid);
    let color = rig.image(ImageFormat::Rgba16F, Samples::One);
    let tiny = 2f32.powi(-24);
    let replace = rig.pipeline(|_| {});
    let [over, add, max] = [Blend::Over, Blend::Add, Blend::Max].map(|blend| rig.pipeline(|d| d.blend = blend));
    let full = rig.full(0.5);
    let cmd = rig.begin(color, None, clear([4.5, -2., tiny, f32::NAN], None), None);
    let at = |x| [x, 0, 1, SIZE];
    rig.draw(cmd, replace, full, 3, at(1), [70_000., -70_000., -3. * tiny, 65504.]);
    for (x, blend, first, second) in [
        (2, over, [8., -4., 2., 1.], [1., 0.5, -1., 0.25]),
        (3, add, [8., -4., 2., 1.], [1., -0.5, -3., 0.25]),
        (4, max, [8., -4., 2., 1.], [1., -0.5, 3., 0.25]),
    ] {
        rig.draw(cmd, replace, full, 3, at(x), first);
        rig.draw(cmd, blend, full, 3, at(x), second);
    }
    rig.e.end_render_pass(cmd).unwrap();
    let off = rig.take(40);
    let readback = buffer(&mut rig.e, rig.mem, off, 40, BufferUsage::TRANSFER_DST);
    assert_eq!(rig.e.copy_image_to_buffer(cmd, color.handle, [0, 2, 5, 1], readback, 0, 36), Err(OutOfBounds));
    rig.e.copy_image_to_buffer(cmd, color.handle, [0, 2, 5, 1], readback, 0, 40).unwrap();
    rig.submit(cmd);
    let mut bytes = [0; 40];
    rig.e.read_memory(rig.mem, off, &mut bytes).unwrap();
    let words: Vec<u16> = bytes.chunks_exact(2).map(|b| u16::from_le_bytes([b[0], b[1]])).collect();
    assert_eq!(&words[..8], &[0x4480, 0xc000, 1, 0x7e00, 0x7c00, 0xfc00, 0x8003, 0x7bff]);
    let texel = |x: usize| -> [f32; 4] { std::array::from_fn(|i| half_value(words[4 * x + i])) };
    assert_eq!(texel(2), [7., -2.5, 0.5, 1.]);
    assert_eq!(texel(3), [9., -4.5, -1., 1.25]);
    assert_eq!(texel(4), [8., -0.5, 3., 1.]);
}

#[test]
fn half_float_textures_filter_and_keep_values_above_one() {
    let mut rig = Rig::new(Paint::Texture);
    let source = rig.image(ImageFormat::Rgba16F, Samples::One);
    let color = rig.image(ImageFormat::Rgba16F, Samples::One);
    for y in 0..SIZE {
        for x in 0..SIZE {
            let mut texel = [0; 8];
            source.format.encode([4. * x as f32, -(y as f32), 100., 0.5], &mut texel);
            rig.e.write_memory(rig.mem, source.offset + u64::from(y * 256 + x * 8), &texel).unwrap();
        }
    }
    let sampler = rig.e.create_sampler(SamplerCreateInfo {
        mag_filter: FilterMode::Linear, min_filter: FilterMode::Linear, wrap_u: WrapMode::ClampToEdge, wrap_v: WrapMode::ClampToEdge,
    }).unwrap();
    rig.e.update_descriptor(rig.set, DescriptorWrite::Image { binding: 0, image: source.handle, sampler }).unwrap();
    let pipeline = rig.pipeline(|_| {});
    let full = rig.full(0.5);
    // Twice as large: pixel x takes the texel position x / 2 + 0.25.
    let scale = 0.5 / SIZE as f32;
    let cmd = rig.begin(color, None, clear([0.; 4], None), None);
    rig.draw(cmd, pipeline, full, 3, ALL, [scale, scale, 0., 0.]);
    rig.finish(cmd);
    for (x, y) in [(0, 0), (3, 4), (7, 2)] {
        let at = |v: u32| (v as f32 / 2. - 0.25).max(0.);
        let got = rig.half(color, x, y);
        let expected = [4. * at(x), -at(y), 100., 0.5];
        // Samplers may keep as little as eight bits of the position.
        assert!(got.iter().zip(expected).all(|(a, b)| (a - b).abs() <= 4. / 256.), "{got:?} {expected:?}");
    }
}

/// A triangle left of the vertical line at `edge` pixels.
fn left_of(edge: f32, z: f32) -> [[f32; 4]; 3] {
    let x = 2. * edge / SIZE as f32 - 1.;
    [[x, -9., z, 1.], [x, 9., z, 1.], [x - 18., 0., z, 1.]]
}

#[test]
fn four_samples_resolve_to_the_covered_fraction_of_each_pixel() {
    let mut rig = Rig::new(Paint::Solid);
    let edges = [1.25, 1.5, 1.75].map(|edge| rig.vertices(&left_of(edge, 0.25)));
    let single = rig.image(ImageFormat::Rgba8, Samples::One);
    let one = rig.pipeline(|_| {});
    let four = rig.pipeline(|d| (d.samples, d.depth_test, d.depth_write) = (Samples::Four, true, true));
    let depth = rig.image(ImageFormat::D32F, Samples::Four);
    let depth_one = rig.image(ImageFormat::D32F, Samples::One);
    let draw = |rig: &mut Rig, cmd, pipeline| for (y, edge) in edges.iter().enumerate() {
        rig.draw(cmd, pipeline, *edge, 3, [0, 2 * y as u32, SIZE, 2], [1.; 4]);
    };
    for format in [ImageFormat::Rgba8, ImageFormat::Bgra8, ImageFormat::Rgba16F] {
        let color = rig.image(format, Samples::Four);
        let resolved = rig.image(format, Samples::One);
        rig.e.write_memory(rig.mem, resolved.offset, &[0x3c; 256 * SIZE as usize]).unwrap();
        // The last column is outside the resolved area.
        let resolve = Resolve { color: Some(resolved.handle), depth: Some(depth_one.handle), area: [0, 0, SIZE - 1, SIZE] };
        let cmd = rig.begin(color, Some(depth), clear([0.; 4], Some(1.)), Some(resolve));
        assert_eq!(rig.e.bind_graphics_pipeline(cmd, one).and_then(|_| {
            rig.e.bind_vertex_buffers(cmd, 0, &[(edges[0], 0, 16)])?;
            rig.e.set_scissor(cmd, ALL)?;
            rig.e.push_constants(cmd, 0, &[0; 16])?;
            rig.e.draw(cmd, 3, 1, 0, 0)
        }), Err(Unsupported));
        draw(&mut rig, cmd, four);
        rig.finish(cmd);
        for (y, covered) in [(0, 0.25), (2, 0.5), (4, 0.75), (6, 0.)] {
            let row = [if covered == 0. { 0. } else { 1. }, covered, 0.];
            for (x, value) in row.into_iter().enumerate() {
                if format == ImageFormat::Rgba16F { assert_eq!(rig.half(resolved, x as u32, y), [value; 4]); }
                else { assert_eq!(rig.bytes(resolved, x as u32, y, 0), [(value * 255. + 0.5) as u8; 4]); }
            }
        }
        let mut outside = [0; 4];
        rig.e.read_memory(rig.mem, resolved.offset + u64::from((SIZE - 1) * format.bytes_per_texel()), &mut outside).unwrap();
        assert_eq!(outside, [0x3c; 4]);
        // Sample zero is 0.375 pixels from the left edge, sample two 0.125.
        assert_eq!([0, 1, 2, 3].map(|s| rig.depth(depth, 1, 0, s)), [1., 1., 0.25, 1.]);
        assert_eq!([0, 2, 4].map(|y| rig.depth(depth_one, 1, y, 0)), [1., 0.25, 0.25]);
    }
    // One sample is all or nothing.
    let cmd = rig.begin(single, None, clear([0.; 4], None), None);
    draw(&mut rig, cmd, one);
    rig.finish(cmd);
    assert_eq!([0, 2, 4].map(|y| rig.bytes::<4>(single, 1, y, 0)[0]), [0, 0, 255]);
}

#[test]
fn slanted_edges_are_watertight_and_resolve_to_partial_coverage() {
    let mut rig = Rig::new(Paint::Solid);
    let color = rig.image(ImageFormat::Rgba16F, Samples::Four);
    let whole = rig.image(ImageFormat::Rgba16F, Samples::One);
    let half = rig.image(ImageFormat::Rgba16F, Samples::One);
    let add = rig.pipeline(|d| (d.samples, d.blend) = (Samples::Four, Blend::Add));
    let (a, b, c, d) = ([-1., -1., 0., 1.], [1., -0.75, 0., 1.], [-1., 1., 0., 1.], [1., 1., 0., 1.]);
    let quad = rig.vertices(&[a, b, c, c, b, d]);
    for (target, count) in [(whole, 6), (half, 3)] {
        let resolve = Resolve { color: Some(target.handle), depth: None, area: ALL };
        let cmd = rig.begin(color, None, clear([0.; 4], None), Some(resolve));
        rig.draw(cmd, add, quad, count, ALL, [1.; 4]);
        rig.finish(cmd);
    }
    let mut partial = 0;
    for y in 1..SIZE {
        for x in 0..SIZE {
            assert_eq!(rig.half(whole, x, y), [1.; 4], "{x} {y}");
            let value = rig.half(half, x, y)[0];
            assert!([0., 0.25, 0.5, 0.75, 1.].contains(&value), "{value}");
            partial += usize::from(value.fract() != 0.);
        }
    }
    assert!(partial >= SIZE as usize / 2, "{partial}");
}

#[test]
fn alpha_to_coverage_writes_the_alpha_fraction_of_the_samples() {
    let mut rig = Rig::new(Paint::Solid);
    let color = rig.image(ImageFormat::Rgba16F, Samples::Four);
    let resolved = rig.image(ImageFormat::Rgba16F, Samples::One);
    let pipeline = rig.pipeline(|d| (d.samples, d.alpha_to_coverage) = (Samples::Four, true));
    let full = rig.full(0.);
    let cmd = rig.begin(color, None, clear([0.; 4], None), Some(Resolve { color: Some(resolved.handle), depth: None, area: ALL }));
    for x in 0..5 { rig.draw(cmd, pipeline, full, 3, [x, 0, 1, SIZE], [1., 0., 0., x as f32 / 4.]); }
    rig.finish(cmd);
    for x in 0..5 { assert_eq!(rig.half(resolved, x, 1)[0], x as f32 / 4.); }
}

#[test]
fn image_commands_copy_resolve_scale_mirror_and_convert() {
    let mut rig = Rig::new(Paint::Solid);
    let four = rig.image(ImageFormat::Rgba16F, Samples::Four);
    let [half, copy] = [0, 1].map(|_| rig.image(ImageFormat::Rgba16F, Samples::One));
    let bytes = rig.image(ImageFormat::Bgra8, Samples::One);
    let pipeline = rig.pipeline(|d| d.samples = Samples::Four);
    let edge = rig.vertices(&left_of(1.5, 0.));
    let cmd = rig.begin(four, None, clear([0.; 4], None), None);
    rig.draw(cmd, pipeline, edge, 3, ALL, [4., -4., 1., 1.]);
    rig.e.end_render_pass(cmd).unwrap();
    let region = |src, dst| ImageRegion { src, dst };
    let nearest = ImageOp::Blit(FilterMode::Nearest);
    let e = &mut rig.e;
    for (src, dst, op, at, error) in [
        (half, four, ImageOp::Resolve, region([0, 0, 4, 4], [0, 0, 4, 4]), Unsupported),
        (four, bytes, ImageOp::Resolve, region([0, 0, 4, 4], [0, 0, 4, 4]), Unsupported),
        (four, copy, ImageOp::Copy, region([0, 0, 4, 4], [0, 0, 4, 4]), Unsupported),
        (four, copy, nearest, region([0, 0, 4, 4], [0, 0, 4, 4]), Unsupported),
        (half, bytes, ImageOp::Copy, region([0, 0, 4, 4], [0, 0, 4, 4]), Unsupported),
        (four, copy, ImageOp::Resolve, region([0, 0, 4, 4], [0, 0, 5, 4]), OutOfBounds),
        (half, copy, ImageOp::Copy, region([6, 0, 9, 1], [0, 0, 3, 1]), OutOfBounds),
        (half, copy, nearest, region([2, 2, 2, 4], [0, 0, 4, 4]), OutOfBounds),
        (half, half, nearest, region([0, 0, 4, 4], [3, 3, 7, 7]), OutOfBounds),
    ] { assert_eq!(e.image_to_image(cmd, src.handle, dst.handle, op, at), Err(error), "{op:?} {at:?}"); }
    // [4, 2, 0, 0 ..] in red, then a mirrored copy, then a linear half-size blit that clamps to bytes.
    e.image_to_image(cmd, four.handle, half.handle, ImageOp::Resolve, region([0, 0, 8, 8], [0, 0, 8, 8])).unwrap();
    e.image_to_image(cmd, half.handle, copy.handle, nearest, region([8, 0, 0, 8], [0, 0, 8, 8])).unwrap();
    e.image_to_image(cmd, half.handle, half.handle, ImageOp::Copy, region([0, 0, 2, 2], [4, 4, 6, 6])).unwrap();
    e.image_to_image(cmd, half.handle, bytes.handle, ImageOp::Blit(FilterMode::Linear), region([1, 0, 5, 4], [0, 0, 2, 2])).unwrap();
    rig.submit(cmd);
    assert_eq!([0, 1, 2].map(|x| rig.half(half, x, 0)), [[4., -4., 1., 1.], [2., -2., 0.5, 0.5], [0.; 4]]);
    assert_eq!([5, 6, 7].map(|x| rig.half(copy, x, 7)), [[0.; 4], [2., -2., 0.5, 0.5], [4., -4., 1., 1.]]);
    assert_eq!([4, 5].map(|x| rig.half(half, x, 5)[0]), [4., 2.]);
    assert_eq!([0, 1].map(|x| rig.bytes::<4>(bytes, x, 0, 0)), [[64, 0, 255, 64], [0; 4]]);
}

#[test]
fn varyings_are_perspective_correct_and_clip_at_the_near_plane() {
    let mut rig = Rig::new(Paint::Position);
    let color = rig.image(ImageFormat::Rgba16F, Samples::One);
    let pipeline = rig.pipeline(|_| {});
    // w runs from 1 to 9 down the target; the first corner is behind the near plane.
    let vertices = rig.vertices(&[[-3., -3., -2., 1.], [9., 0., 3., 5.], [-9., 9., 8., 9.]]);
    let cmd = rig.begin(color, None, clear([0.; 4], None), None);
    rig.draw(cmd, pipeline, vertices, 3, ALL, [0.; 4]);
    rig.finish(cmd);
    let mut covered = 0;
    for y in 0..SIZE {
        for x in 0..SIZE {
            let [cx, cy, cz, cw] = rig.half(color, x, y);
            if cw == 0. { continue }
            covered += 1;
            let ndc = [x, y].map(|v| (v as f32 + 0.5) * 2. / SIZE as f32 - 1.);
            assert!((cx / cw - ndc[0]).abs() < 0.01 && (cy / cw - ndc[1]).abs() < 0.01, "{x} {y}: {cx} {cy} {cw}");
            assert!(cz >= -0.01 && cz <= cw, "{x} {y}: {cz}");
        }
    }
    assert!(covered > 8 && covered < 64, "{covered}");
}

#[test]
fn a_late_or_stopped_submission_ends_inside_any_command_and_loses_the_context() {
    #[derive(Clone, Copy, Debug)]
    enum Work { Nothing, Draws, Triangle, Hidden, Clear, Resolve, DepthResolve, Blit, Copy, Fill, Rows }
    use Work::*;
    let (width, height) = (32, 256);
    // With no time left the first look at the clock, 4096 steps in, ends the work.
    for (work, limit, stopped) in [Nothing, Draws, Triangle, Hidden, Clear, Resolve, DepthResolve, Blit, Copy, Fill, Rows].into_iter()
        .flat_map(|work| [(work, Duration::ZERO, false), (work, Duration::from_secs(60), true)]) {
        let mut rig = Rig::new(Paint::Solid);
        let four = matches!(work, Resolve | DepthResolve);
        let samples = if four { Samples::Four } else { Samples::One };
        let width = if four { 16 } else { width };
        let color = rig.sized(width, height, ImageFormat::Rgba8, samples);
        let depth = rig.sized(width, height, ImageFormat::D32F, samples);
        let target = rig.sized(width, height, if matches!(work, DepthResolve) { ImageFormat::D32F } else { ImageFormat::Rgba8 }, Samples::One);
        let pipeline = rig.pipeline(|d| if matches!(work, Hidden) {
            (d.depth_test, d.depth_write, d.depth_compare) = (true, false, CompareOp::Never);
        });
        let full = rig.full(0.5);
        let written = match work { Resolve | DepthResolve | Blit | Copy | Fill | Rows => target, _ => color };
        let bytes = written.offset as usize..(written.offset + 256 * u64::from(height)) as usize;
        let set = recording(&mut rig.e);
        rig.e.begin_render_pass(set, color.handle, Some(depth.handle), clear([1.; 4], Some(1.))).unwrap();
        rig.finish(set);

        let cmd = recording(&mut rig.e);
        let load = super::Clear { color: None, depth: None };
        let e = &mut rig.e;
        let whole = [0, 0, width, height];
        let region = ImageRegion { src: whole, dst: whole };
        match work {
            Nothing => {}
            Draws => {
                // Enough draws to run out of time before the pass clears anything.
                e.begin_render_pass(cmd, color.handle, None, super::Clear { color: Some([0.; 4]), depth: None }).unwrap();
                e.set_viewport(cmd, [0., 0., width as f32, height as f32, 0., 1.]).unwrap();
                rig.draw(cmd, pipeline, full, 3, whole, RED);
                for _ in 0..4096 { rig.e.draw(cmd, 3, 1, 0, 0).unwrap(); }
                rig.e.end_render_pass(cmd).unwrap();
            }
            Triangle | Hidden => {
                e.begin_render_pass(cmd, color.handle, Some(depth.handle), load).unwrap();
                e.set_viewport(cmd, [0., 0., width as f32, height as f32, 0., 1.]).unwrap();
                rig.draw(cmd, pipeline, full, 3, whole, RED);
                rig.e.end_render_pass(cmd).unwrap();
            }
            Clear => {
                e.begin_render_pass(cmd, color.handle, None, super::Clear { color: Some([0.; 4]), depth: None }).unwrap();
                e.end_render_pass(cmd).unwrap();
            }
            Resolve | DepthResolve => {
                let (to, none) = (Some(target.handle), None);
                let (color_to, depth_to) = if matches!(work, Resolve) { (to, none) } else { (none, to) };
                let resolve = super::Resolve { color: color_to, depth: depth_to, area: whole };
                e.begin_resolve_pass(cmd, color.handle, Some(depth.handle), load, Some(resolve)).unwrap();
                e.end_render_pass(cmd).unwrap();
            }
            Blit => e.image_to_image(cmd, color.handle, target.handle, ImageOp::Blit(FilterMode::Linear), region).unwrap(),
            Copy => e.image_to_image(cmd, color.handle, target.handle, ImageOp::Copy, region).unwrap(),
            Fill | Rows => {
                let buffer = buffer(e, rig.mem, target.offset, 256 * u64::from(height), BufferUsage::TRANSFER_DST);
                // Many short commands share the steps of one submission.
                for _ in 0..64 {
                    if matches!(work, Fill) { e.fill_buffer(cmd, buffer, 0, 256 * u64::from(height), 0x1234).unwrap(); }
                    else { e.copy_image_to_buffer(cmd, color.handle, whole, buffer, 0, 256).unwrap(); }
                }
            }
        }
        rig.e.end(cmd).unwrap();
        let soft = rig.e.soft_mut();
        soft.set_hang_limit(limit);
        soft.stop_with(Arc::new(AtomicBool::new(stopped)));
        // Skip only the pre-execute check for execution work so the first mid-command check fires.
        soft.set_skip_checks(usize::from(!matches!(work, Nothing | Draws)));
        let before = soft.pool()[bytes.clone()].to_vec();
        let fault = if stopped { Fault::Lost } else { Fault::Timeout };
        assert_eq!(rig.e.submit(&[cmd], None), Err(ContextLost(fault)), "{work:?}");
        assert_eq!(rig.e.submit(&[], None), Err(ContextLost(fault)));
        let after = &rig.e.context().pool()[bytes];
        // The first and the last texel.
        let [first, last] = [0, after.len() - 256 + 4 * (width as usize - 1)].map(|at| after[at..at + 4] != before[at..at + 4]);
        // The fills and copies repeat, so only the others show where they ended.
        match work {
            Nothing | Draws | Hidden => assert!(after == before, "{work:?}"),
            Fill | Rows => {}
            _ => assert_eq!((first, last), (true, false), "{work:?}"),
        }
    }
}

#[test]
fn draws_without_a_triangle_or_an_instance_cost_nothing() {
    let mut rig = Rig::new(Paint::Solid);
    let color = rig.image(ImageFormat::Rgba8, Samples::One);
    let pipeline = rig.pipeline(|_| {});
    let full = rig.full(0.5);
    let cmd = rig.begin(color, None, clear(BLUE, None), None);
    rig.draw(cmd, pipeline, full, 3, [0, 0, 1, 1], RED);
    rig.e.set_scissor(cmd, ALL).unwrap();
    for (count, instances) in [(0, u32::MAX), (2, u32::MAX), (3, 0)] { rig.e.draw(cmd, count, instances, 0, 0).unwrap(); }
    // The watchdog would end four billion passes over an empty draw.
    rig.e.soft_mut().set_hang_limit(Duration::from_secs(1));
    rig.finish(cmd);
    assert_eq!(rig.bytes(color, 3, 3, 0), [0, 0, 255, 255]);
}

#[test]
fn corners_that_cancel_next_to_the_eye_plane_stay_inside_the_viewport() {
    let mut rig = Rig::new(Paint::Solid);
    let color = rig.image(ImageFormat::Rgba8, Samples::One);
    let pipeline = rig.pipeline(|_| {});
    let (big, tiny) = (f32::MAX, f32::from_bits(1));
    let values = [-big, -1., -tiny, 0., tiny, 1., big];
    let corner = |n: usize| [values[n % 7], values[n / 7 % 7], values[n / 49 % 7], values[n / 343 % 7]];
    // Steps that are coprime to the number of corners mix them without a pattern.
    let vertices: Vec<_> = (0..1200).map(|n| corner(n * 1009 % 2401)).collect();
    let buffer = rig.vertices(&vertices);
    let cmd = rig.begin(color, None, clear(BLUE, None), None);
    rig.e.set_viewport(cmd, [-32768., 32767., 65535., -65535., 0., 1.]).unwrap();
    rig.draw(cmd, pipeline, buffer, 1200, ALL, RED);
    rig.finish(cmd);
}
