//! SPIR-V through the domain's SM120 vertex and fragment programs, rasterizer and copy engine.
#![cfg(feature = "mock-hw")]
#![forbid(unsafe_code)]

use makepad_os_gpu_exec::*;
use makepad_os_nv::eng3d::{nvce97_set_pipeline_program_address_a, nvce97_set_pipeline_program_address_b, Stage};
use makepad_os_nv::gpu_exec::{NvGpuContext, NvIsaBackend, DOMAIN_TEXTURE_POOL_BYTES};
use makepad_os_nv::{launch::f32_bytes, GpuPtr, NvConfig, NvDevice, SimNvTransport};
use makepad_shader::spirv::*;
use std::sync::{mpsc, Arc, Mutex};
use std::thread;
use std::time::Duration;

type Device<'a> = Arc<Mutex<NvDevice<'a, SimNvTransport>>>;
type Exec<'a> = VkExec<NvGpuContext<'a, SimNvTransport>>;

const CAP: u64 = 64 << 10;
const PAGE: u64 = 4096;
const CLEAR: [f32; 4] = [0.125, 0.25, 0.75, 1.0];
const TINTS: [[f32; 4]; 2] = [[0.5, 1.0, 0.25, 1.0], [1.0, 0.25, 0.5, 1.0]];
const TRIANGLE: [[f32; 8]; 3] = [
    [-1.,  1., 0.5, 1.,  1., 0., 0., 1.],
    [ 1.,  1., 0.5, 1.,  0., 1., 0., 1.],
    [-1., -1., 0.5, 1.,  0., 0., 1., 1.],
];

fn device(tx: &SimNvTransport) -> Device<'_> {
    Arc::new(Mutex::new(NvDevice::probe_and_boot_with(tx, None, NvConfig::mock()).unwrap()))
}

fn executor<'a>(dev: &Device<'a>) -> Exec<'a> {
    VkExec::new(NvGpuContext::new(dev.clone(), CAP).unwrap(), Arc::new(NvIsaBackend))
}

fn shutdown(tx: &SimNvTransport, dev: Device<'_>) {
    let d = Arc::into_inner(dev).unwrap().into_inner().unwrap();
    assert_eq!((d.domain_channel_count(), d.vram_live_allocs(), d.pinned_live_count()), (0, 0, 0));
    assert_eq!(tx.with_hw(|hw, _| hw.threed_object_count()), 0);
    d.shutdown().unwrap();
    assert_eq!(tx.live_dma_allocs(), 0);
    assert_eq!(tx.with_hw(|hw, _| hw.rm_object_count()), 0);
}

fn complete(vm: &mut Exec<'_>, cmd: Handle) -> u64 {
    let fence = vm.create_fence().unwrap();
    let SubmitOutcome::Submitted(seq) = vm.submit(&[cmd], Some(fence)).unwrap() else { panic!("busy on an idle VM") };
    assert!(!vm.fence_status(fence).unwrap());
    assert_eq!(vm.poll_fences(), Ok(seq));
    assert!(vm.fence_status(fence).unwrap());
    seq
}

fn variable(b: &mut SpvBuilder, class: u32, ty: u32, decoration: u32, value: u32) -> u32 {
    let ptr = b.type_pointer(class, ty);
    let var = b.global_variable(ptr, class, 0);
    b.decorate(var, decoration, &[value]);
    var
}

fn result(b: &mut SpvBuilder, op: u32, ty: u32, args: &[u32]) -> u32 {
    let id = b.id();
    let mut operands = vec![ty, id];
    operands.extend_from_slice(args);
    spv_inst(&mut b.functions, op, &operands);
    id
}

// Pass clip position and RGBA through the vertex stage. The fragment program
// multiplies the interpolated color by the vec4 at set 0, binding 5.
fn shader(stage: Stage) -> Vec<u32> {
    let mut b = SpvBuilder::new();
    let f = b.type_f32();
    let v4 = b.type_vector(f, 4);
    let void = b.type_void();
    let signature = b.type_function(void, &[]);
    let (main, label) = (b.id(), b.id());
    spv_inst(&mut b.functions, OP_FUNCTION, &[void, main, 0, signature]);
    spv_inst(&mut b.functions, OP_LABEL, &[label]);
    match stage {
        Stage::Vertex => {
            let pos = variable(&mut b, SC_INPUT, v4, DECO_LOCATION, 0);
            let color = variable(&mut b, SC_INPUT, v4, DECO_LOCATION, 1);
            let clip = variable(&mut b, SC_OUTPUT, v4, DECO_BUILT_IN, BUILTIN_POSITION);
            let varying = variable(&mut b, SC_OUTPUT, v4, DECO_LOCATION, 2);
            b.entry_point(EXEC_MODEL_VERTEX, main, "main", &[pos, color, clip, varying]);
            for (input, output) in [(pos, clip), (color, varying)] {
                let value = result(&mut b, OP_LOAD, v4, &[input]);
                spv_inst(&mut b.functions, OP_STORE, &[output, value]);
            }
        }
        Stage::Fragment => {
            let varying = variable(&mut b, SC_INPUT, v4, DECO_LOCATION, 2);
            let out = variable(&mut b, SC_OUTPUT, v4, DECO_LOCATION, 0);
            let block = b.intern_type(OP_TYPE_STRUCT, &[v4]);
            b.decorate(block, DECO_BLOCK, &[]);
            b.member_decorate(block, 0, DECO_OFFSET, &[0]);
            let tint = variable(&mut b, SC_UNIFORM, block, DECO_BINDING, 5);
            b.decorate(tint, DECO_DESCRIPTOR_SET, &[0]);
            b.entry_point(EXEC_MODEL_FRAGMENT, main, "main", &[varying, out]);
            b.execution_mode(main, EXEC_MODE_ORIGIN_UPPER_LEFT);
            let ptr = b.type_pointer(SC_UNIFORM, v4);
            let zero = b.const_u32(0);
            let field = result(&mut b, OP_ACCESS_CHAIN, ptr, &[tint, zero]);
            let scale = result(&mut b, OP_LOAD, v4, &[field]);
            let color = result(&mut b, OP_LOAD, v4, &[varying]);
            let pixel = result(&mut b, OP_F_MUL, v4, &[color, scale]);
            spv_inst(&mut b.functions, OP_STORE, &[out, pixel]);
        }
    }
    spv_inst(&mut b.functions, OP_RETURN, &[]);
    spv_inst(&mut b.functions, OP_FUNCTION_END, &[]);
    b.finish()
}

fn host_buffer(vm: &mut Exec<'_>, usage: BufferUsage, data: &[u8]) -> (Handle, Handle) {
    let size = data.len() as u64;
    let mem = vm.allocate_memory(size, 256, Placement::HostVisible).unwrap();
    vm.write_memory(mem, 0, data).unwrap();
    let buf = vm.create_buffer(size, usage).unwrap();
    vm.bind_buffer_memory(buf, mem, 0).unwrap();
    (mem, buf)
}

fn image(vm: &mut Exec<'_>, usage: ImageUsage) -> (u64, Handle) {
    let mem = vm.allocate_memory(32 * 256, 256, Placement::Device).unwrap();
    let color = vm.create_image(ImageCreateInfo {
        width: 32, height: 32, format: ImageFormat::Rgba8, row_pitch: None, usage, samples: Samples::One,
    }).unwrap();
    vm.bind_image_memory(color, mem, 0).unwrap();
    (vm.memory_info(mem).unwrap().va, color)
}

fn graphics(vertex_module: Handle, fragment_module: Handle, layout: Handle, blend: Blend) -> GraphicsPipelineDesc {
    GraphicsPipelineDesc {
        vertex_module, vertex_entry: "main".into(), fragment_module, fragment_entry: "main".into(), layout,
        vertex_layout: DrawVertexLayout { vertex_words: 8, instance_words: 0, attrs: vec![
            VertexAttr { location: 0, step: VertexStep::Vertex, word_offset: 0, words: 4 },
            VertexAttr { location: 1, step: VertexStep::Vertex, word_offset: 4, words: 4 },
        ] },
        cull: Cull::None, front_ccw: true, depth_test: false, depth_write: false, depth_compare: CompareOp::Less, blend,
        samples: Samples::One, alpha_to_coverage: false,
    }
}

struct Scene {
    target_va: u64,
    color: Handle,
    pipeline: Handle,
    vertices: Handle,
    set: Handle,
    readback: Handle,
    pixels: Handle,
}

impl Scene {
    fn new(vm: &mut Exec<'_>, vertices: &[[f32; 8]], tints: [[f32; 4]; 2], blend: Blend) -> Self {
        let (target_va, color) = image(vm, ImageUsage::COLOR_ATTACHMENT | ImageUsage::TRANSFER_SRC);
        let (pixels, readback) = host_buffer(vm, BufferUsage::TRANSFER_DST, &[0xa5; 32 * 32 * 4]);
        let (_, vertices) = host_buffer(vm, BufferUsage::VERTEX, &f32_bytes(vertices.as_flattened()));
        let (mem, uniform) = host_buffer(vm, BufferUsage::UNIFORM, &[0; 256 + 16]);
        vm.write_memory(mem, 0, &f32_bytes(&tints[0])).unwrap();
        vm.write_memory(mem, 256, &f32_bytes(&tints[1])).unwrap();
        let sets = vm.create_descriptor_set_layout(&[
            DescriptorBinding { binding: 5, ty: DescriptorType::UniformBufferDynamic }
        ]).unwrap();
        let set = vm.allocate_descriptor_set(sets).unwrap();
        vm.write_descriptor(set, 5, uniform, 0, 16).unwrap();
        let layout = vm.create_pipeline_layout(&[sets], None).unwrap();
        let vertex_module = vm.create_shader_module(&shader(Stage::Vertex)).unwrap();
        let fragment_module = vm.create_shader_module(&shader(Stage::Fragment)).unwrap();
        let pipeline = vm.create_graphics_pipeline(graphics(vertex_module, fragment_module, layout, blend)).unwrap();
        Self { target_va, color, pipeline, vertices, set, readback, pixels }
    }

    fn begin(&self, vm: &mut Exec<'_>) -> Handle {
        let cmd = vm.create_command_buffer().unwrap();
        vm.begin(cmd).unwrap();
        vm.begin_render_pass(cmd, self.color, None, Clear { color: Some(CLEAR), depth: None }).unwrap();
        vm.bind_graphics_pipeline(cmd, self.pipeline).unwrap();
        vm.bind_vertex_buffers(cmd, 0, &[(self.vertices, 0, 32)]).unwrap();
        vm.set_viewport(cmd, [0., 0., 32., 32., 0., 1.]).unwrap();
        cmd
    }

    fn end(&self, vm: &mut Exec<'_>, cmd: Handle) {
        vm.end_render_pass(cmd).unwrap();
        vm.copy_image_to_buffer(cmd, self.color, [0, 0, 32, 32], self.readback, 0, 128).unwrap();
        vm.end(cmd).unwrap();
    }

    fn triangle(&self, vm: &mut Exec<'_>, tint: u32) -> Handle {
        let cmd = self.begin(vm);
        vm.bind_descriptor_sets(cmd, 0, &[self.set], &[256 * tint]).unwrap();
        vm.draw(cmd, 3, 1, 0, 0).unwrap();
        self.end(vm, cmd);
        cmd
    }

    fn check(&self, vm: &Exec<'_>, expected: impl Fn(u32, u32) -> [u8; 4]) {
        let mut frame = [0; 32 * 32 * 4];
        vm.read_memory(self.pixels, 0, &mut frame).unwrap();
        for (i, pixel) in frame.chunks_exact(4).enumerate() {
            let (x, y) = (i as u32 % 32, i as u32 / 32);
            assert_eq!(pixel, expected(x, y), "pixel ({x}, {y})");
        }
    }

    fn check_triangle(&self, vm: &Exec<'_>, tint: [f32; 4]) {
        self.check(vm, |x, y| {
            // Screen corners (0,0), (32,0), (0,32). Pixel centers exactly
            // on the bottom-right diagonal belong to the other triangle.
            let u = (x as f32 + 0.5) / 32.;
            let v = (y as f32 + 0.5) / 32.;
            if u + v >= 1. { return CLEAR.map(unorm) }
            let color = [1. - u - v, u, v, 1.];
            std::array::from_fn(|k| unorm(color[k] * tint[k]))
        });
    }
}

fn unorm(value: f32) -> u8 { (value.clamp(0., 1.) * 255.).round() as u8 }

#[test]
fn tier2_spirv_clear_and_triangle_pixels() {
    let tx = SimNvTransport::default();
    let dev = device(&tx);
    let mut vm = executor(&dev);
    let scene = Scene::new(&mut vm, &TRIANGLE, TINTS, Blend::Replace);
    let cmd = scene.triangle(&mut vm, 0);
    let before = tx.with_hw(|hw, _| hw.stats);
    {
        let busy = dev.lock().unwrap();
        let id = vm.context().domain_id();
        let last = busy.domain_last_fence(id);
        assert_eq!(vm.submit(&[cmd], None), Ok(SubmitOutcome::RingFull));
        assert_eq!(busy.domain_last_fence(id), last);
        assert_eq!(tx.with_hw(|hw, _| hw.stats), before);
    }
    complete(&mut vm, cmd);
    scene.check_triangle(&vm, TINTS[0]);
    let after = tx.with_hw(|hw, _| hw.stats);
    assert_eq!(after.doorbells - before.doorbells, 1);
    assert_eq!(after.ce_launches - before.ce_launches, 1);
    assert_eq!(after.clears_3d - before.clears_3d, 1);
    assert_eq!(after.draws_3d - before.draws_3d, 1);
    assert_eq!(after.fragments_3d - before.fragments_3d, 32 * 31 / 2);
    assert!(after.sass_insts > before.sass_insts);
    assert_eq!(vm.destroy().quarantined_bytes, 0);
    shutdown(&tx, dev);
}

#[test]
fn tier2_spirv_indexed_quad_scissor_and_blend() {
    let tx = SimNvTransport::default();
    let dev = device(&tx);
    let mut vm = executor(&dev);
    let quad = [[-1., 1.], [1., 1.], [1., -1.], [-1., -1.]].map(|[x, y]| [x, y, 0.5, 1., 1., 1., 1., 1.]);
    let tints = [[0.25, 0.125, 0.5, 0.5], [0.125, 0.25, 0., 0.25]];
    let scene = Scene::new(&mut vm, &quad, tints, Blend::Over);
    let cmd = scene.begin(&mut vm);
    // The two draws in one submission have different index widths and
    // different banks. Each draws the full quad through its own scissor.
    for (i, ty) in [IndexType::U16, IndexType::U32].into_iter().enumerate() {
        let indices = [0u32, 0, 1, 2, 2, 3, 0];
        let data: Vec<u8> = match ty {
            IndexType::U16 => indices.into_iter().flat_map(|x| (x as u16).to_le_bytes()).collect(),
            IndexType::U32 => indices.into_iter().flat_map(u32::to_le_bytes).collect(),
        };
        let (_, index) = host_buffer(&mut vm, BufferUsage::INDEX, &data);
        vm.bind_index_buffer(cmd, index, 0, ty).unwrap();
        vm.bind_descriptor_sets(cmd, 0, &[scene.set], &[256 * i as u32]).unwrap();
        vm.set_scissor(cmd, [4 + 12 * i as u32, 6, 12, 17]).unwrap();
        vm.draw_indexed(cmd, 6, 1, 1, 0, 0).unwrap();
    }
    scene.end(&mut vm, cmd);
    complete(&mut vm, cmd);
    let clear = CLEAR.map(unorm);
    scene.check(&vm, |x, y| {
        if !(4..28).contains(&x) || !(6..23).contains(&y) { return clear }
        let src = tints[usize::from(x >= 16)];
        std::array::from_fn(|k| unorm(src[k] + f32::from(clear[k]) / 255. * (1. - src[3])))
    });
    assert_eq!(tx.with_hw(|hw, _| hw.stats.draws_3d), 2);
    assert_eq!(vm.destroy().quarantined_bytes, 0);
    shutdown(&tx, dev);
}

#[test]
fn tier2_buffer_to_image_and_back_roundtrip() {
    let tx = SimNvTransport::default();
    let dev = device(&tx);
    let mut vm = executor(&dev);
    let (_, img) = image(&mut vm, ImageUsage::TRANSFER_DST | ImageUsage::TRANSFER_SRC);
    let data: Vec<u8> = (0..340).map(|i| (i * 73 + 19) as u8).collect();
    let (_, src) = host_buffer(&mut vm, BufferUsage::TRANSFER_SRC, &data);
    let mut expected = [0xa5; 576];
    let (mem, dst) = host_buffer(&mut vm, BufferUsage::TRANSFER_DST, &expected);
    let cmd = vm.create_command_buffer().unwrap();
    vm.begin(cmd).unwrap();
    vm.copy_buffer_to_image(cmd, src, 12, 52, img, [5, 7, 9, 6]).unwrap();
    vm.pipeline_barrier(cmd).unwrap();
    // Include the zero border so mistakes in the two origins cannot cancel.
    vm.copy_image_to_buffer(cmd, img, [3, 6, 12, 8], dst, 20, 68).unwrap();
    vm.end(cmd).unwrap();
    complete(&mut vm, cmd);
    for y in 0..8 {
        let at = 20 + 68 * y;
        expected[at..at + 48].fill(0);
        if (1..=6).contains(&y) {
            let from = 12 + 52 * (y - 1);
            expected[at + 8..at + 44].copy_from_slice(&data[from..from + 36]);
        }
    }
    let mut got = [0; 576];
    vm.read_memory(mem, 0, &mut got).unwrap();
    assert_eq!(got, expected);
    assert_eq!(tx.with_hw(|hw, _| hw.threed_object_count()), 0);
    assert_eq!(vm.destroy().quarantined_bytes, 0);
    shutdown(&tx, dev);
}

#[test]
fn tier2_graphics_multi_vm_fault_isolation_and_teardown() {
    let tx = SimNvTransport::default();
    let dev = device(&tx);
    let initial = dev.lock().unwrap().free_vram_bytes();
    let (mut a, mut b) = (executor(&dev), executor(&dev));
    let (id_a, id_b) = (a.context().domain_id(), b.context().domain_id());
    let sa = Scene::new(&mut a, &TRIANGLE, TINTS, Blend::Replace);
    let sb = Scene::new(&mut b, &TRIANGLE, TINTS, Blend::Replace);
    let first = sa.triangle(&mut a, 0);
    let bad = sb.triangle(&mut b, 0);
    let seq = complete(&mut a, first);
    sa.check_triangle(&a, TINTS[0]);
    {
        let mut d = dev.lock().unwrap();
        assert_ne!(d.domain_pdb_dma(id_a), d.domain_pdb_dma(id_b));
        assert_eq!(d.domain_va_walk(id_a, sb.target_va), None);
        assert_eq!(d.domain_va_walk(id_b, sa.target_va), None);
        let chid = d.domain_chid(id_a).unwrap();
        for stage in [Stage::Vertex, Stage::Fragment] {
            let slot = stage.pipeline_slot();
            let va = tx.with_hw(|hw, _| {
                let hi = hw.threed_reg(chid, nvce97_set_pipeline_program_address_a(slot)).unwrap();
                let lo = hw.threed_reg(chid, nvce97_set_pipeline_program_address_b(slot)).unwrap();
                u64::from(hi) << 32 | u64::from(lo)
            });
            assert_eq!(va % 256, 0);
            assert!(!d.domain_va_walk(id_a, va).unwrap().3);
            assert_eq!(d.domain_va_walk(id_b, va), None);
        }
        // The target is the first allocation in B's power-of-two heap.
        // Revoke write permission so the first clear faults in the GPU page walk.
        let base = GpuPtr(sb.target_va);
        d.unmap_domain_vram(id_b, base, CAP).unwrap();
        d.map_domain_vram(id_b, base, CAP, false).unwrap();
    }
    assert!(matches!(b.submit(&[bad], None), Ok(SubmitOutcome::Submitted(_))));
    let lost = GpuError::ContextLost(Fault::Mmu { va: sb.target_va });
    assert_eq!(b.poll_fences(), Err(lost.clone()));
    assert_eq!(b.submit(&[bad], None), Err(lost));
    assert_eq!(tx.with_hw(|hw, _| hw.stats.mmu_faults), 1);

    let second = sa.triangle(&mut a, 1);
    assert!(complete(&mut a, second) > seq);
    sa.check_triangle(&a, TINTS[1]);
    {
        let mut d = dev.lock().unwrap();
        assert_eq!(d.info().chid, 0);
        let canary = d.alloc_vram(PAGE, PAGE).unwrap();
        let done = d.memset32(canary, 0x1234_5678, 1).unwrap();
        assert_eq!(d.completed_fence(), done);
        let mut word = [0; 4];
        d.dma_d2h(&mut word, canary).unwrap();
        assert_eq!(word, 0x1234_5678u32.to_le_bytes());
        d.free_vram(canary).unwrap();
        assert_eq!((d.fault_va(), d.domain_fault_va(id_a), d.domain_fault_va(id_b)), (None, None, Some(sb.target_va)));
        assert_eq!(d.free_vram_bytes(), initial - 2 * (CAP + PAGE));
    }
    // Each VM owns its heap, a VS+FS page, three host buffers and staging.
    let bytes = CAP + 4 * PAGE + NvConfig::mock().staging_bytes as u64;
    let expected = Teardown { reclaimed_bytes: bytes, quarantined_bytes: 0 };
    assert_eq!(b.destroy(), expected);
    assert_eq!(dev.lock().unwrap().free_vram_bytes(), initial - CAP - PAGE);
    assert_eq!(a.destroy(), expected);
    assert_eq!(dev.lock().unwrap().free_vram_bytes(), initial);
    shutdown(&tx, dev);
}

// The vertex shader passes texel coordinates in the first two varying lanes.
// Both dimensions must survive the bank upload for every sample to land.
fn texture_fragment() -> Vec<u32> {
    let mut b = SpvBuilder::new();
    b.capability(CAP_IMAGE_QUERY);
    let f = b.type_f32();
    let v2 = b.type_vector(f, 2);
    let v4 = b.type_vector(f, 4);
    let u = b.type_u32();
    let u2 = b.type_vector(u, 2);
    let image = b.type_image(f, DIM_2D, false, false);
    let sampled = b.type_sampled_image(image);
    let texture = variable(&mut b, SC_UNIFORM_CONSTANT, sampled, DECO_BINDING, 3);
    b.decorate(texture, DECO_DESCRIPTOR_SET, &[0]);
    let varying = variable(&mut b, SC_INPUT, v4, DECO_LOCATION, 2);
    let out = variable(&mut b, SC_OUTPUT, v4, DECO_LOCATION, 0);
    let void = b.type_void();
    let signature = b.type_function(void, &[]);
    let (main, label) = (b.id(), b.id());
    b.entry_point(EXEC_MODEL_FRAGMENT, main, "main", &[varying, out]);
    b.execution_mode(main, EXEC_MODE_ORIGIN_UPPER_LEFT);
    spv_inst(&mut b.functions, OP_FUNCTION, &[void, main, 0, signature]);
    spv_inst(&mut b.functions, OP_LABEL, &[label]);
    let coords = result(&mut b, OP_LOAD, v4, &[varying]);
    let xy = result(&mut b, OP_VECTOR_SHUFFLE, v2, &[coords, coords, 0, 1]);
    let handle = result(&mut b, OP_LOAD, sampled, &[texture]);
    let raw = result(&mut b, OP_IMAGE, image, &[handle]);
    let zero = b.const_u32(0);
    let size = result(&mut b, OP_IMAGE_QUERY_SIZE_LOD, u2, &[raw, zero]);
    let dims = result(&mut b, OP_CONVERT_U_TO_F, v2, &[size]);
    let uv = result(&mut b, OP_F_DIV, v2, &[xy, dims]);
    let pixel = result(&mut b, OP_IMAGE_SAMPLE_IMPLICIT_LOD, v4, &[handle, uv]);
    spv_inst(&mut b.functions, OP_STORE, &[out, pixel]);
    spv_inst(&mut b.functions, OP_RETURN, &[]);
    spv_inst(&mut b.functions, OP_FUNCTION_END, &[]);
    b.finish()
}

const TEXTURE: ImageCreateInfo = ImageCreateInfo {
    width: 4, height: 4, format: ImageFormat::Rgba8, row_pitch: Some(64), samples: Samples::One,
    usage: ImageUsage::SAMPLED,
};
const NEAREST: SamplerCreateInfo = SamplerCreateInfo {
    mag_filter: FilterMode::Nearest, min_filter: FilterMode::Nearest,
    wrap_u: WrapMode::ClampToEdge, wrap_v: WrapMode::ClampToEdge,
};
const COMBINED: DescriptorBinding = DescriptorBinding { binding: 3, ty: DescriptorType::CombinedImageSampler };
const FRAME: usize = 16 * 16 * 4;

fn frame_info() -> ImageCreateInfo {
    ImageCreateInfo {
        width: 16, height: 16, format: ImageFormat::Rgba8, row_pitch: None, samples: Samples::One,
        usage: ImageUsage::COLOR_ATTACHMENT | ImageUsage::TRANSFER_SRC,
    }
}

fn quad(u_offset: f32) -> Vec<u8> {
    let vertices = [[-1., 1.], [1., 1.], [1., -1.], [-1., 1.], [1., -1.], [-1., -1.]]
        .map(|[x, y]| [x, y, 0.5, 1., u_offset + 2. * (1. + x), 2. * (1. - y), 0., 0.]);
    f32_bytes(vertices.as_flattened())
}

fn gradient(i: u8) -> [u8; 4] { [17 + 11 * i, 7 + 16 * i, 201, 255] }

fn check_quad(frame: &[u8], bgra: bool) {
    assert_eq!(frame.len(), FRAME);
    for (i, pixel) in frame.chunks_exact(4).enumerate() {
        let (x, y) = (i % 16, i / 16);
        let mut expected = gradient((x / 4 + 4 * (y / 4)) as u8);
        if bgra { expected.swap(0, 2); }
        assert_eq!(pixel, expected, "pixel ({x}, {y})");
    }
}

#[test]
fn tier2_spirv_textured_quad_and_tex_size_pixels() {
    let tx = SimNvTransport::default();
    let dev = device(&tx);
    let mut vm = executor(&dev);
    let memory = vm.allocate_memory(2 * PAGE, 256, Placement::Device).unwrap();
    let color = vm.create_image(frame_info()).unwrap();
    vm.bind_image_memory(color, memory, 0).unwrap();
    let rgba = vm.create_image(ImageCreateInfo { usage: ImageUsage::SAMPLED | ImageUsage::TRANSFER_DST, ..TEXTURE }).unwrap();
    let bgra = vm.create_image(ImageCreateInfo { format: ImageFormat::Bgra8, ..TEXTURE }).unwrap();
    for image in [rgba, bgra] { vm.bind_image_memory(image, memory, PAGE).unwrap(); }
    let data: Vec<u8> = (0..16).flat_map(gradient).collect();
    let (_, upload) = host_buffer(&mut vm, BufferUsage::TRANSFER_SRC, &data);
    let (_, vertices) = host_buffer(&mut vm, BufferUsage::VERTEX, &[quad(0.), quad(4.)].concat());
    let (pixels, readback) = host_buffer(&mut vm, BufferUsage::TRANSFER_DST, &[0xa5; 2 * FRAME]);
    let sets = vm.create_descriptor_set_layout(&[COMBINED]).unwrap();
    let layout = vm.create_pipeline_layout(&[sets], None).unwrap();
    let vs = vm.create_shader_module(&shader(Stage::Vertex)).unwrap();
    let fs = vm.create_shader_module(&texture_fragment()).unwrap();
    let pipeline = vm.create_graphics_pipeline(graphics(vs, fs, layout, Blend::Replace)).unwrap();
    let cmd = vm.create_command_buffer().unwrap();
    vm.begin(cmd).unwrap();
    vm.copy_buffer_to_image(cmd, upload, 0, 16, rgba, [0, 0, 4, 4]).unwrap();
    vm.pipeline_barrier(cmd).unwrap();
    vm.bind_pipeline(cmd, pipeline).unwrap();
    vm.bind_vertex_buffers(cmd, 0, &[(vertices, 0, 32)]).unwrap();
    // Two views in one submission force distinct header and sampler slots.
    // The second quad's coordinates are one full texture past the right edge.
    for (i, (image, wrap_u)) in [(rgba, WrapMode::ClampToEdge), (bgra, WrapMode::Repeat)].into_iter().enumerate() {
        let sampler = vm.create_sampler(SamplerCreateInfo { wrap_u, ..NEAREST }).unwrap();
        let set = vm.allocate_descriptor_set(sets).unwrap();
        vm.update_descriptor(set, DescriptorWrite::Image { binding: 3, image, sampler }).unwrap();
        vm.begin_render_pass(cmd, color, None, Clear { color: Some(CLEAR), depth: None }).unwrap();
        vm.bind_descriptor_sets(cmd, 0, &[set], &[]).unwrap();
        vm.draw(cmd, 6, 1, i as u32 * 6, 0).unwrap();
        vm.end_render_pass(cmd).unwrap();
        vm.copy_image_to_buffer(cmd, color, [0, 0, 16, 16], readback, (i * FRAME) as u64, 64).unwrap();
        vm.pipeline_barrier(cmd).unwrap();
    }
    vm.end(cmd).unwrap();
    complete(&mut vm, cmd);
    let mut frames = [0; 2 * FRAME];
    vm.read_memory(pixels, 0, &mut frames).unwrap();
    check_quad(&frames[..FRAME], false);
    check_quad(&frames[FRAME..], true);
    let stats = tx.with_hw(|hw, _| hw.stats);
    assert_eq!((stats.draws_3d, stats.fragments_3d), (2, 512));
    let bytes = CAP + 4 * PAGE + (NvConfig::mock().staging_bytes + DOMAIN_TEXTURE_POOL_BYTES) as u64;
    assert_eq!(vm.destroy(), Teardown { reclaimed_bytes: bytes, quarantined_bytes: 0 });
    shutdown(&tx, dev);
}

// One workgroup writes the sixteen packed RGBA texels consumed by the draw.
fn gradient_compute() -> Vec<u32> {
    let mut b = SpvBuilder::new();
    let u = b.type_u32();
    let xyz = b.type_vector(u, 3);
    let gid = variable(&mut b, SC_INPUT, xyz, DECO_BUILT_IN, BUILTIN_GLOBAL_INVOCATION_ID);
    let array = b.type_runtime_array(u, 4);
    let block = b.intern_type(OP_TYPE_STRUCT, &[array]);
    b.decorate(block, DECO_BLOCK, &[]);
    b.member_decorate(block, 0, DECO_OFFSET, &[0]);
    let dst = variable(&mut b, SC_STORAGE_BUFFER, block, DECO_BINDING, 0);
    b.decorate(dst, DECO_DESCRIPTOR_SET, &[0]);
    let elem = b.type_pointer(SC_STORAGE_BUFFER, u);
    let zero = b.const_u32(0);
    let start = b.const_u32(0xffc9_0711);
    let step = b.const_u32(0x100b);
    let void = b.type_void();
    let signature = b.type_function(void, &[]);
    let (main, label) = (b.id(), b.id());
    b.entry_point(EXEC_MODEL_GL_COMPUTE, main, "main", &[gid]);
    b.execution_mode_args(main, EXEC_MODE_LOCAL_SIZE, &[16, 1, 1]);
    spv_inst(&mut b.functions, OP_FUNCTION, &[void, main, 0, signature]);
    spv_inst(&mut b.functions, OP_LABEL, &[label]);
    let id = result(&mut b, OP_LOAD, xyz, &[gid]);
    let i = result(&mut b, OP_COMPOSITE_EXTRACT, u, &[id, 0]);
    let delta = result(&mut b, OP_I_MUL, u, &[i, step]);
    let pixel = result(&mut b, OP_I_ADD, u, &[start, delta]);
    let pointer = result(&mut b, OP_ACCESS_CHAIN, elem, &[dst, zero, i]);
    spv_inst(&mut b.functions, OP_STORE, &[pointer, pixel]);
    spv_inst(&mut b.functions, OP_RETURN, &[]);
    spv_inst(&mut b.functions, OP_FUNCTION_END, &[]);
    b.finish()
}

// Stand in for a VMM woken by the completion interrupt. The worker borrows
// the simulated transport until the VM shuts down.
struct Vm<'scope> {
    worker: GpuWorker<'scope>,
    events: mpsc::Receiver<()>,
    wakes: u64,
}

impl<'scope> Vm<'scope> {
    fn new<'env>(scope: &'scope thread::Scope<'scope, 'env>, dev: &Device<'env>,
        hang_deadline: Duration, shader_pool: Option<ShaderPool>) -> Self {
        let (tx, events) = mpsc::channel();
        let config = WorkerConfig { capacity: 4, hang_deadline, shader_pool, wake: Arc::new(move || tx.send(()).unwrap()) };
        let ctx = NvGpuContext::new(dev.clone(), CAP).unwrap();
        let worker = GpuWorker::spawn_scoped(scope, thread::Builder::new(), ctx, Arc::new(NvIsaBackend), config).unwrap();
        Self { worker, events, wakes: 0 }
    }

    fn call(&mut self, op: GpuOp) -> Result<GpuReply, GpuError> {
        let id = self.wakes;
        self.worker.try_enqueue(GpuRequest { id, op }).unwrap();
        self.events.recv_timeout(Duration::from_millis(800)).unwrap();
        self.wakes += 1;
        let reply = self.worker.try_recv().unwrap();
        assert_eq!(reply.id, id);
        reply.result
    }

    fn handle(&mut self, op: GpuOp) -> Handle {
        let GpuReply::Handle(h) = self.call(op).unwrap() else { panic!("missing handle") };
        h
    }

    fn done(&mut self, op: GpuOp) { assert_eq!(self.call(op), Ok(GpuReply::Done)); }

    fn buffer(&mut self, size: u64, usage: BufferUsage) -> (Handle, Handle) {
        let memory = self.handle(GpuOp::AllocateMemory { len: size, align: 256, place: Placement::HostVisible });
        let buffer = self.handle(GpuOp::CreateBuffer { size, usage });
        self.done(GpuOp::BindBufferMemory { buffer, memory, offset: 0 });
        (memory, buffer)
    }

    fn compute(&mut self, dst: Handle) -> Vec<RecordCmd> {
        let shader = self.handle(GpuOp::CreateShaderModule(gradient_compute().into()));
        let binding = DescriptorBinding { binding: 0, ty: DescriptorType::StorageBuffer };
        let sets = self.handle(GpuOp::CreateDescriptorSetLayout(Arc::from([binding])));
        let layout = self.handle(GpuOp::CreatePipelineLayout { sets: Arc::from([sets]), push: None });
        let pipeline = self.handle(GpuOp::CreateComputePipeline { layout, shader, entry: "main".into() });
        let set = self.handle(GpuOp::AllocateDescriptorSet(sets));
        let write = DescriptorWrite::Buffer { binding: 0, buffer: dst, offset: 0, range: 64 };
        self.done(GpuOp::UpdateDescriptor { set, write });
        vec![
            RecordCmd::BindPipeline(pipeline),
            RecordCmd::BindDescriptorSets { first: 0, sets: Arc::from([set]), dynamic: Arc::from([]) },
            RecordCmd::Dispatch([1; 3]),
            RecordCmd::Barrier,
        ]
    }
}

#[test]
fn tier2_gpu_worker_nv_compute_and_graphics_roundtrip() {
    use GpuOp::*;
    let tx = SimNvTransport::default();
    let dev = device(&tx);
    let initial = dev.lock().unwrap().free_vram_bytes();
    thread::scope(|scope| {
        let (jobs, tasks) = mpsc::sync_channel::<ShaderTask>(1);
        let compiler = scope.spawn(move || {
            let mut count = 0;
            for task in tasks { task(); count += 1; }
            count
        });
        let pool: ShaderPool = Arc::new(move |task| jobs.try_send(task).map_err(|e| match e {
            mpsc::TrySendError::Full(task) | mpsc::TrySendError::Disconnected(task) => task,
        }));
        let mut vm = Vm::new(scope, &dev, Duration::from_secs(1), Some(pool));
        // A free on an idle timeline must return the budget before the next
        // allocation, even though no submission has ever needed a poll.
        let all = vm.handle(AllocateMemory { len: CAP, align: 256, place: Placement::Device });
        vm.done(FreeMemory(all));
        let (texels, upload) = vm.buffer(64, BufferUsage::STORAGE | BufferUsage::TRANSFER_SRC);
        let mut commands = vm.compute(upload);
        let (pixels, readback) = vm.buffer(FRAME as u64, BufferUsage::TRANSFER_DST);
        let data = quad(0.);
        let (vbo, vertices) = vm.buffer(data.len() as u64, BufferUsage::VERTEX);
        vm.done(WriteMemory { memory: vbo, offset: 0, data: data.into() });

        let memory = vm.handle(AllocateMemory { len: 2 * PAGE, align: 256, place: Placement::Device });
        let color = vm.handle(CreateImage(frame_info()));
        let image = vm.handle(CreateImage(ImageCreateInfo { usage: ImageUsage::SAMPLED | ImageUsage::TRANSFER_DST, ..TEXTURE }));
        vm.done(BindImageMemory { image: color, memory, offset: 0 });
        vm.done(BindImageMemory { image, memory, offset: PAGE });
        let sampler = vm.handle(CreateSampler(NEAREST));
        let sets = vm.handle(CreateDescriptorSetLayout(Arc::from([COMBINED])));
        let layout = vm.handle(CreatePipelineLayout { sets: Arc::from([sets]), push: None });
        let set = vm.handle(AllocateDescriptorSet(sets));
        vm.done(UpdateDescriptor { set, write: DescriptorWrite::Image { binding: 3, image, sampler } });
        let vs = vm.handle(CreateShaderModule(shader(Stage::Vertex).into()));
        let fs = vm.handle(CreateShaderModule(texture_fragment().into()));
        let duplicate = vm.handle(CreateShaderModule(texture_fragment().into()));
        vm.done(DestroyShaderModule(duplicate));
        let pipeline = vm.handle(CreateGraphicsPipeline(graphics(vs, fs, layout, Blend::Replace)));
        commands.extend([
            RecordCmd::BufferToImage { src: upload, offset: 0, row_pitch: 16, dst: image, rect: [0, 0, 4, 4] },
            RecordCmd::Barrier,
            RecordCmd::BeginRenderPass { color, depth: None, clear: Clear { color: Some(CLEAR), depth: None }, resolve: None },
            RecordCmd::BindPipeline(pipeline),
            RecordCmd::BindDescriptorSets { first: 0, sets: Arc::from([set]), dynamic: Arc::from([]) },
            RecordCmd::BindVertexBuffers { first: 0, bindings: Arc::from([(vertices, 0, 32)]) },
            RecordCmd::Draw { count: 6, instances: 1, first: 0, first_instance: 0 },
            RecordCmd::EndRenderPass,
            RecordCmd::ImageToBuffer { src: color, rect: [0, 0, 16, 16], dst: readback, offset: 0, row_pitch: 64 },
        ]);
        let cmd = vm.handle(CreateCommandBuffer);
        vm.done(Record { cmd, commands: commands.into() });
        let fence = vm.handle(CreateFence);
        let reply = vm.call(Submit { commands: Arc::from([cmd]), fence: Some(fence) }).unwrap();
        assert!(matches!(reply, GpuReply::Submit(SubmitOutcome::Submitted(seq)) if seq > 0));
        vm.done(WaitFence(fence));
        assert_eq!(vm.call(FenceStatus(fence)), Ok(GpuReply::FenceStatus(true)));
        let expected: Vec<u8> = (0..16).flat_map(gradient).collect();
        assert_eq!(vm.call(ReadMemory { memory: texels, offset: 0, len: 64 }), Ok(GpuReply::Bytes(expected.into())));
        let reply = vm.call(ReadMemory { memory: pixels, offset: 0, len: FRAME }).unwrap();
        let GpuReply::Bytes(frame) = reply else { panic!("missing readback") };
        check_quad(&frame, false);
        let stats = tx.with_hw(|hw, _| hw.stats);
        assert_eq!((stats.launches, stats.threads, stats.draws_3d, stats.fragments_3d), (1, 16, 1, 256));
        vm.done(DestroyCommandBuffer(cmd));
        vm.done(DestroySampler(sampler));
        vm.done(DestroyImage(image));
        vm.done(DestroyPipeline(pipeline));
        vm.done(DestroyFence(fence));
        // Two code pages, three host buffers, the reserved heap and both private rings.
        let bytes = CAP + 5 * PAGE + (NvConfig::mock().staging_bytes + DOMAIN_TEXTURE_POOL_BYTES) as u64;
        let report = Teardown { reclaimed_bytes: bytes, quarantined_bytes: 0 };
        assert_eq!(vm.call(Shutdown), Ok(GpuReply::Shutdown(report)));
        assert!(vm.wakes > 0);
        assert_eq!(vm.worker.shutdown().unwrap(), report);
        assert_eq!(compiler.join().unwrap(), 5, "three parses and two ISA compiles");
    });
    assert_eq!(dev.lock().unwrap().free_vram_bytes(), initial);
    shutdown(&tx, dev);
}

#[test]
fn tier2_worker_deadline_and_device_fault_destroy_only_the_vm_channel() {
    for fault in [Fault::Timeout, Fault::Mmu { va: 0 }] {
        let tx = SimNvTransport::default();
        let dev = device(&tx);
        let initial = dev.lock().unwrap().free_vram_bytes();
        thread::scope(|scope| {
            // The mock executes synchronously on the doorbell. A zero host
            // deadline expires before its first poll. A stopped engine reports
            // an RC event with VA zero through the domain's MMU fault path.
            let deadline = if fault == Fault::Timeout { Duration::ZERO } else {
                tx.with_hw(|hw, _| hw.config.step_budget = 1);
                Duration::from_secs(1)
            };
            let mut vm = Vm::new(scope, &dev, deadline, None);
            let (_, buffer) = vm.buffer(64, BufferUsage::STORAGE);
            let commands = vm.compute(buffer);
            let cmd = vm.handle(GpuOp::CreateCommandBuffer);
            vm.done(GpuOp::Record { cmd, commands: commands.into() });
            let lost = Err(GpuError::ContextLost(fault));
            assert_eq!(vm.call(GpuOp::Submit { commands: Arc::from([cmd]), fence: None }), lost);
            assert_eq!(vm.call(GpuOp::CreateFence), lost);
            {
                let mut d = dev.lock().unwrap();
                assert_eq!((d.domain_channel_count(), d.free_vram_bytes()), (0, initial));
                assert_eq!((d.info().chid, d.fault_va()), (0, None));
                let canary = d.alloc_vram(PAGE, PAGE).unwrap();
                let seq = d.memset32(canary, 0x4567_abcd, 1).unwrap();
                assert_eq!(d.completed_fence(), seq);
                d.free_vram(canary).unwrap();
            }
            let bytes = CAP + 2 * PAGE + NvConfig::mock().staging_bytes as u64;
            assert_eq!(vm.worker.shutdown().unwrap(), Teardown { reclaimed_bytes: bytes, quarantined_bytes: 0 });
        });
        shutdown(&tx, dev);
    }
}
