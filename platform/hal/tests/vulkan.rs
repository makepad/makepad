//! Native Vulkan coverage. These tests never substitute the CPU rasterizer for a device.
#![cfg(any(target_os = "linux", target_os = "android"))]

use makepad_hal::ledger::Kind;
use makepad_hal::spirv::SpirvPipeline;
use makepad_hal::*;
use makepad_shader::shader_ir::*;
use makepad_shader::shader_ir_spirv::ir_to_spirv;
use makepad_vulkan::{vk, Entry};
use std::time::{Duration, Instant};

const TEX: Id = Id::new(1, 1);
const VERTEX: Id = Id::new(1, 1);
const INDEX: Id = Id::new(2, 1);
const PIPE: Id = Id::new(1, 1);
const WINDOW: Id = Id::new(1, 1);

// The device ledger is process-wide. Tests can use it concurrently except while one
// measures an exact change in its pool bytes.
static DEVICE_TESTS: std::sync::RwLock<()> = std::sync::RwLock::new(());

struct TestHal {
    hal: std::sync::Arc<Hal>,
    _device: std::sync::RwLockReadGuard<'static, ()>,
}

impl std::ops::Deref for TestHal {
    type Target = std::sync::Arc<Hal>;
    fn deref(&self) -> &Self::Target { &self.hal }
}

fn open() -> (TestHal, HalInfo) {
    let guard = DEVICE_TESTS.read().unwrap();
    let (hal, info) = open_device();
    (TestHal { hal, _device: guard }, info)
}

fn open_device() -> (std::sync::Arc<Hal>, HalInfo) {
    // Require a graphics device and successful HAL initialization.
    // The probe runs once per process: the system loader's first instance creation is not safe
    // against other threads doing the same (it crashed inside vkCreateInstance when the tests'
    // probes raced); the HAL itself creates its instance under Device::shared's lock.
    static PROBE: std::sync::OnceLock<Result<(), String>> = std::sync::OnceLock::new();
    let probe = PROBE.get_or_init(|| (|| {
        let entry = unsafe { Entry::load() }?;
        let app = vk::ApplicationInfo::default().api_version(vk::API_VERSION_1_1);
        let instance = unsafe { entry.create_instance(&vk::InstanceCreateInfo::default().application_info(&app), None) }
            .map_err(|e| format!("Vulkan 1.1 instance unavailable: {e:?}"))?;
        let devices = unsafe { instance.enumerate_physical_devices() };
        let found = devices.as_ref().is_ok_and(|devices| devices.iter().any(|physical| unsafe {
            instance.get_physical_device_properties(*physical).api_version >= vk::API_VERSION_1_1
                && instance.get_physical_device_queue_family_properties(*physical).iter()
                    .any(|q| q.queue_count != 0 && q.queue_flags.contains(vk::QueueFlags::GRAPHICS))
        }));
        unsafe { instance.destroy_instance(None); }
        if found { Ok(()) } else { Err(format!("no Vulkan 1.1 graphics device ({devices:?})")) }
    })());
    probe.as_ref().expect("Vulkan graphics device");
    let hal = Hal::new();
    let info = hal.open(&OpenReq { backend: backend_id::VULKAN, flags: open_flags::OFFSCREEN_WINDOWS, ..Default::default() });
    assert_eq!(info.backend, backend_id::VULKAN, "a Vulkan device exists but HAL initialization failed");
    assert_eq!(info.dialect, dialect::SPIRV);
    (hal, info)
}

fn until(hal: &Hal, sid: u32, mut accept: impl FnMut(HalEvent<'_>) -> bool) {
    let deadline = Instant::now() + Duration::from_secs(30);
    let mut store = EventStore::new(sid, 64, 65536);
    loop {
        assert!(Instant::now() < deadline, "Vulkan event deadline");
        let mut buf = store.buf();
        let n = hal.pump(10_000_000, &mut buf);
        let mut grow = None;
        for (_, event) in store.reader(n, buf.arena_len) {
            match event {
                HalEvent::PipelineFailed { log, .. } => panic!("pipeline: {}", String::from_utf8_lossy(log)),
                HalEvent::DeviceLost { .. } => panic!("Vulkan device lost"),
                // a payload larger than the arena comes next: grow it, as the platform does
                HalEvent::PayloadSize { bytes } => grow = Some(bytes as usize),
                _ => {}
            }
            if accept(event) { return; }
        }
        if let Some(bytes) = grow { store = EventStore::new(sid, 64, bytes); }
    }
}

fn frame_done(hal: &Hal, sid: u32, frame: u64) -> u64 {
    let mut ns = 0;
    until(hal, sid, |e| match e {
        HalEvent::FrameDone { frame: done, gpu_ns, .. } if done == frame => { ns = gpu_ns; true }
        _ => false,
    });
    ns
}

fn shader() -> Vec<u8> {
    let mut ir = IrModule::new();
    let vec4 = ir.vec_ty(4, IrScalar::F32);
    let mut vertex = IrFunction::new("vertex_main".into(), TY_VOID);
    vertex.entry = Some(IrEntry { stage: IrStage::Vertex,
        inputs: vec![IrEntryIo { name: "geometry".into(), ty: vec4, binding: IrIoBinding::Location(0) }],
        outputs: vec![IrEntryIo { name: "position".into(), ty: vec4, binding: IrIoBinding::Builtin(IrBuiltinIo::Position) }] });
    let input = vertex.expr(ExprKind::EntryIn(0), vec4);
    let output = vertex.expr(ExprKind::EntryOut(0), vec4);
    vertex.body.extend([Stmt::Assign(output, input), Stmt::Return(NO_EXPR)]);
    let mut fragment = IrFunction::new("fragment_main".into(), TY_VOID);
    fragment.entry = Some(IrEntry { stage: IrStage::Fragment, inputs: Vec::new(),
        outputs: vec![IrEntryIo { name: "color".into(), ty: vec4, binding: IrIoBinding::Location(0) }] });
    let one = fragment.expr(ExprKind::Lit(IrLit::F32(1.0)), TY_F32);
    let color = fragment.expr(ExprKind::Construct(vec![one; 4]), vec4);
    let output = fragment.expr(ExprKind::EntryOut(0), vec4);
    fragment.body.extend([Stmt::Assign(output, color), Stmt::Return(NO_EXPR)]);
    ir.functions.extend([vertex, fragment]);
    SpirvPipeline { vertex: ir_to_spirv(&ir, 0, false).unwrap(), fragment: ir_to_spirv(&ir, 1, false).unwrap(),
        texture_base: 0, sampler_base: 0, depth_binding: u32::MAX, instance_binding: u32::MAX,
        pick_binding: u32::MAX, pick_texture_base: u32::MAX, textures: Vec::new(), samplers: Vec::new(), sampler_textures: Vec::new(), xr_vertex: Vec::new(), xr_fragment: Vec::new() }.encode()
}

fn resources(hal: &Hal, sid: u32) {
    resources_with_geometry(hal, sid, &[-1.0, -1.0, 0.0, 1.0, 1.0, -1.0, 0.0, 1.0, 0.0, 1.0, 0.0, 1.0], &[0, 1, 2]);
}

fn resources_with_geometry(hal: &Hal, sid: u32, vertices: &[f32], indices: &[u16]) {
    let mut w = CmdWriter::new(sid);
    w.texture_create(TEX, usage::RENDER_TARGET | usage::SAMPLED, format::RGBA8, 32, 32, [1, 1], Attr::default());
    let vertices: Vec<u8> = vertices.iter().flat_map(|v| v.to_le_bytes()).collect();
    let indices: Vec<u8> = indices.iter().flat_map(|i| i.to_le_bytes()).collect();
    w.buffer_create(VERTEX, buffer_kind::VERTEX, vertices.len() as u64, Attr::default());
    w.buffer_update(VERTEX, 0, &vertices);
    w.buffer_create(INDEX, buffer_kind::INDEX, indices.len() as u64, Attr::default());
    w.buffer_update(INDEX, 0, &indices);
    let blob = CmdWriter::pipeline_blob(PipelineDesc { outputs: 1, ..Default::default() }, &shader(),
        &[u32::MAX, u32::MAX, u32::MAX, u32::MAX, u32::MAX, 0], &[16]);
    w.pipeline_create(PIPE, dialect::SPIRV, Attr::default(), &blob);
    hal.submit(&w.buf());
    until(hal, sid, |e| matches!(e, HalEvent::PipelineReady { pipeline } if pipeline == PIPE));
    assert_eq!(hal.with_world(|w| w.session(sid).unwrap().stats.bad_args), 0);
}

fn pass(texture: Id, width: u32, height: u32, clear: [f32; 4]) -> Pass {
    Pass { color: [texture, Id::NONE, Id::NONE, Id::NONE], load: [pass_load::CLEAR; 5],
        clear: [clear; 4], viewport: [0.0, 0.0, width as f32, height as f32], dpi: 1.0, ..Default::default() }
}

fn draw() -> Draw {
    Draw { pipeline: PIPE, vb: VERTEX, ib: INDEX, index: [0, 3], inst: Inst::none(1),
        scissor: [f32::NAN; 4], ..Default::default() }
}

// Variant creation is asynchronous. Warm frames are real GPU submissions too; wait until a
// frame encoded every draw, then check that frame's counters and timestamp.
fn rendered(hal: &Hal, sid: u32, target: Id, kind: u32, size: [u32; 2], first: u64) -> (u64, u64) {
    let deadline = Instant::now() + Duration::from_secs(30);
    let mut frame = first;
    loop {
        assert!(Instant::now() < deadline, "pipeline variant did not become drawable");
        let before = hal.with_world(|w| w.session(sid).unwrap().stats);
        let mut w = CmdWriter::new(sid);
        w.frame_begin(frame, FrameMeta::default());
        w.pass(pass(if kind & !target::FLAGS == target::WINDOW { Id::NONE } else { target }, size[0], size[1], [0.0, 0.0, 0.0, 1.0]));
        let third = size[0] as f32 / 3.0;
        let mut left = draw(); left.scissor = [0.0, 0.0, third, size[1] as f32];
        let mut middle = draw(); middle.scissor = [third, 0.0, third, size[1] as f32];
        w.draw(left); w.draw(middle);
        let mut second = pass(if kind & !target::FLAGS == target::WINDOW { Id::NONE } else { target }, size[0], size[1], [0.0; 4]);
        second.load[0] = pass_load::LOAD;
        w.pass(second);
        let mut right = draw(); right.scissor = [2.0 * third, 0.0, size[0] as f32 - 2.0 * third, size[1] as f32];
        w.draw(right); w.frame_end(target, kind);
        hal.submit(&w.buf());
        let gpu_ns = frame_done(hal, sid, frame);
        let after = hal.with_world(|w| w.session(sid).unwrap().stats);
        assert_eq!(after.bad_args, 0);
        assert_eq!(after.passes - before.passes, 2);
        assert_eq!(after.draws - before.draws, 3);
        if before.skipped_draws == after.skipped_draws { return (frame, gpu_ns); }
        frame += 1;
    }
}

fn pixels(hal: &Hal, sid: u32, req: u32) -> Vec<u8> {
    let mut pixels = Vec::new();
    until(hal, sid, |e| match e {
        HalEvent::Readback { req: got, status, lease, .. } if got == req => {
            // SAFETY: this process pumped the event and takes its lease once.
            let p = unsafe { makepad_hal::lease::Held::from_payload(lease) }.unwrap();
            assert_eq!(status, readback::OK); pixels = p.to_vec(); true
        }
        _ => false,
    });
    pixels
}

#[test]
fn cull_mode_front_and_back_pixel_guard() {
    let (hal, info) = open();
    let sid = info.session;
    // Two clip-space rows, bottom then top. Left indices wind CCW, right CW.
    resources_with_geometry(&hal, sid, &[
        -1.0, -1.0, 0.0, 1.0,  0.0, -1.0, 0.0, 1.0,  1.0, -1.0, 0.0, 1.0,
        -1.0,  1.0, 0.0, 1.0,  0.0,  1.0, 0.0, 1.0,  1.0,  1.0, 0.0, 1.0,
    ], &[0, 1, 4, 0, 4, 3, 1, 5, 2, 1, 4, 5]);
    let mut w = CmdWriter::new(sid);
    let pair = Draw { index: [0, 12], ..draw() };
    let clear = pass(TEX, 32, 32, [0.0, 0.0, 0.0, 1.0]);
    let finish_texture = |w: &mut CmdWriter, frame: u64| {
        w.frame_end(TEX, target::TEXTURE);
        hal.submit(&w.buf());
        frame_done(&hal, sid, frame);
        w.clear();
        w.texture_readback(TEX, frame as u32, [0, 0, 32, 32]);
        hal.submit(&w.buf());
        pixels(&hal, sid, frame as u32)
    };
    let stats = || hal.with_world(|world| world.session(sid).unwrap().stats);
    let halves = |rgba: &[u8], y: usize| -> [[u8; 4]; 2] {
        assert_eq!(rgba.len(), 32 * 32 * 4);
        [8, 24].map(|x| {
            let at = (y * 32 + x) * 4;
            rgba[at..at + 4].try_into().unwrap()
        })
    };
    let white = [255; 4];
    let black = [0, 0, 0, 255];
    let both = Draw::CULL | Draw::CULL_FRONT;
    for (frame, flags, expected) in [
        (1, 0, [white, white]),
        (2, Draw::CULL, [white, black]),
        (3, Draw::CULL_FRONT, [black, white]),
        (4, both, [black, black]),
    ] {
        let before = stats();
        w.clear();
        w.frame_begin(frame, FrameMeta::default());
        w.pass(clear);
        w.draw(Draw { flags, ..pair });
        let rgba = finish_texture(&mut w, frame);
        assert_eq!(halves(&rgba, 16), expected, "cull flags {flags:#x}");
        let after = stats();
        let invalid = u64::from(flags == both);
        assert_eq!(after.bad_args - before.bad_args, invalid, "bad arguments for {flags:#x}");
        assert_eq!(after.skipped_draws - before.skipped_draws, invalid, "skipped draws for {flags:#x}");
    }

    // Keep the first pass's strip. Each following strip isolates a change of cull mode.
    w.clear();
    w.frame_begin(5, FrameMeta::default());
    w.pass(clear);
    w.draw(Draw { flags: Draw::CULL_FRONT, scissor: [0.0, 0.0, 32.0, 8.0], ..pair });
    let mut load = clear;
    load.load[0] = pass_load::LOAD;
    w.pass(load);
    for (y, flags) in [(8.0, Draw::CULL), (16.0, Draw::CULL_FRONT), (24.0, 0)] {
        w.draw(Draw { flags, scissor: [0.0, y, 32.0, 8.0], ..pair });
    }
    let rgba = finish_texture(&mut w, 5);
    for (y, expected) in [(4, [black, white]), (12, [white, black]), (20, [black, white]), (28, [white, white])] {
        assert_eq!(halves(&rgba, y), expected, "cross-pass and in-pass cull transitions at y={y}");
    }

    // Seed the retained window image. The right half must stay green through the partial repaint.
    let base_frame = 6;
    w.clear();
    w.window_create(WINDOW, window_kind::NORMAL, Id::NONE, [0.0, 0.0, 32.0, 32.0], false);
    let before = stats();
    w.frame_begin(base_frame, FrameMeta::default());
    w.pass(pass(Id::NONE, 32, 32, [0.0, 1.0, 0.0, 1.0]));
    w.frame_end(WINDOW, target::WINDOW);
    hal.submit(&w.buf());
    frame_done(&hal, sid, base_frame);
    let seed = stats();
    assert_eq!((seed.draws - before.draws, seed.bad_args - before.bad_args, seed.skipped_draws - before.skipped_draws),
        (0, 0, 0), "the seed frame is a clean clear");

    w.clear();
    w.frame_begin(base_frame + 1, FrameMeta::default());
    let damage = w.put_rects(&[[0.0, 0.0, 16.0, 32.0]]);
    w.pass(Pass { color: [Id::NONE; 4], damage, damage_since: base_frame, ..clear });
    w.draw(Draw { flags: Draw::CULL, damage: 1, ..pair });
    w.draw(Draw { flags: both, damage: 0, ..pair });
    w.frame_end(WINDOW, target::WINDOW);
    hal.submit(&w.buf());
    frame_done(&hal, sid, base_frame + 1);
    let after = stats();
    assert_eq!(after.draws - seed.draws, 2, "both submitted draws are counted");
    assert_eq!(after.bad_args - seed.bad_args, 1, "off-damage invalid flags report one error");
    assert_eq!(after.skipped_draws - seed.skipped_draws, 1, "only the invalid draw is skipped");
    w.clear();
    w.snapshot(WINDOW, 7);
    hal.submit(&w.buf());
    assert_eq!(halves(&pixels(&hal, sid, 7), 16), [white, [0, 255, 0, 255]], "only the left half was repainted");
}

#[cfg(target_os = "linux")]
fn sampled_shader() -> Vec<u8> {
    use makepad_shader::shader_output::TextureType;
    let mut ir = IrModule::new();
    let vec2 = ir.vec_ty(2, IrScalar::F32);
    let vec4 = ir.vec_ty(4, IrScalar::F32);
    let texture = ir.ty(IrTy::Texture(TextureType::Texture2d));
    let sampler = ir.ty(IrTy::Sampler(false));
    ir.globals.push(IrGlobal { kind: IrGlobalKind::Io(IrIo::Texture(TextureType::Texture2d)), name: Default::default(), ty: texture, binding: Some(0) });
    ir.globals.push(IrGlobal { kind: IrGlobalKind::Sampler(0), name: Default::default(), ty: sampler, binding: Some(1) });
    let mut vertex = IrFunction::new("vertex_main".into(), TY_VOID);
    vertex.entry = Some(IrEntry { stage: IrStage::Vertex,
        inputs: vec![IrEntryIo { name: "geometry".into(), ty: vec4, binding: IrIoBinding::Location(0) }],
        outputs: vec![IrEntryIo { name: "position".into(), ty: vec4, binding: IrIoBinding::Builtin(IrBuiltinIo::Position) },
            IrEntryIo { name: "uv".into(), ty: vec2, binding: IrIoBinding::Location(0) }] });
    let input = vertex.expr(ExprKind::EntryIn(0), vec4);
    let position = vertex.expr(ExprKind::EntryOut(0), vec4);
    let xy = vertex.expr(ExprKind::Swizzle(input, [0, 1, 0, 0], 2), vec2);
    let half = vertex.expr(ExprKind::Lit(IrLit::F32(0.5)), TY_F32);
    let minus_half = vertex.expr(ExprKind::Lit(IrLit::F32(-0.5)), TY_F32);
    let scale = vertex.expr(ExprKind::Construct(vec![half, minus_half]), vec2);
    let offset = vertex.expr(ExprKind::Construct(vec![half, half]), vec2);
    let scaled = vertex.expr(ExprKind::Binary(BinOp::Mul, xy, scale), vec2);
    let uv = vertex.expr(ExprKind::Binary(BinOp::Add, scaled, offset), vec2);
    let uv_out = vertex.expr(ExprKind::EntryOut(1), vec2);
    vertex.body.extend([Stmt::Assign(position, input), Stmt::Assign(uv_out, uv), Stmt::Return(NO_EXPR)]);
    let mut fragment = IrFunction::new("fragment_main".into(), TY_VOID);
    fragment.entry = Some(IrEntry { stage: IrStage::Fragment,
        inputs: vec![IrEntryIo { name: "uv".into(), ty: vec2, binding: IrIoBinding::Location(0) }],
        outputs: vec![IrEntryIo { name: "color".into(), ty: vec4, binding: IrIoBinding::Location(0) }] });
    let tex = fragment.expr(ExprKind::Global(0), texture);
    let coord = fragment.expr(ExprKind::EntryIn(0), vec2);
    let color = fragment.expr(ExprKind::Sample(Box::new(IrSample { tex, tex_type: TextureType::Texture2d,
        sampler: 0, kind: SampleKind::Implicit, method: Default::default(), coord,
        lod: NO_EXPR, dx: NO_EXPR, dy: NO_EXPR, reference: NO_EXPR })), vec4);
    let output = fragment.expr(ExprKind::EntryOut(0), vec4);
    fragment.body.extend([Stmt::Assign(output, color), Stmt::Return(NO_EXPR)]);
    ir.functions.extend([vertex, fragment]);
    SpirvPipeline { vertex: ir_to_spirv(&ir, 0, false).unwrap(), fragment: ir_to_spirv(&ir, 1, false).unwrap(),
        texture_base: 0, sampler_base: 1, depth_binding: u32::MAX, instance_binding: u32::MAX,
        pick_binding: u32::MAX, pick_texture_base: u32::MAX, textures: vec![0],
        samplers: vec![makepad_hal::spirv::SpirvSampler { filter: 0, address: 1, compare: false, pixel: false, anisotropy: 1 }], sampler_textures: Vec::new(), xr_vertex: Vec::new(), xr_fragment: Vec::new() }.encode()
}

#[cfg(target_os = "linux")]
#[test]
fn dmabuf_export_import_second_session_samples_identical_pixels() {
    let (hal, owner) = open();
    hal.dmabuf_supported(owner.session).expect("Vulkan DMA-BUF support");
    let reader = hal.open(&OpenReq { backend: backend_id::VULKAN, ..Default::default() });
    assert_ne!(reader.session, 0);
    let input: Vec<u8> = (0..16u8).flat_map(|i| [i * 11, 255 - i * 13, i * 7, 255]).collect();
    let expected: Vec<u8> = input.chunks_exact(4).flat_map(|p| [p[2], p[1], p[0], p[3]]).collect();
    let mut w = CmdWriter::new(owner.session);
    w.texture_create(TEX, usage::SAMPLED | usage::RENDER_TARGET | usage::SHARED, format::BGRA8, 4, 4, [1, 1], Attr::default());
    w.texture_update(TEX, 0, [0, 0, 4, 4], 0, &input);
    w.texture_share(TEX);
    hal.submit(&w.buf());
    let mut ticket = 0;
    until(&hal, owner.session, |e| match e {
        HalEvent::TextureShared { texture, handle } if texture == TEX => { ticket = handle; true }
        _ => false,
    });
    assert_ne!(ticket, 0, "advertised DMA-BUF export failed");
    let native = hal.dmabuf_handle(owner.session, ticket).expect("export descriptor");
    // Register the duplicated FD, not the export ticket: this forces vkAllocateMemory
    // import and a second VkImage instead of the in-process Arc<Image> fast path.
    let descriptor = dmabuf::DmaBuf { fd: native.fd.try_clone().unwrap(), width: native.width, height: native.height,
        fourcc: native.fourcc, modifier: native.modifier, offset: native.offset, row_pitch: native.row_pitch,
        allocation_size: native.allocation_size, sample_only: true, opaque: None, timeline_fd: None };
    let imported = unsafe { hal.dmabuf_register(reader.session, descriptor) }.unwrap();
    drop(native);
    let source = Id::new(2, 1);
    let mut w = CmdWriter::new(reader.session);
    w.texture_import(source, imported, texture_handle::NATIVE);
    hal.submit(&w.buf());
    until(&hal, reader.session, |e| match e {
        HalEvent::TextureImported { texture, ok } if texture == source => { assert!(ok); true }
        _ => false,
    });
    hal.dmabuf_release(reader.session, imported);
    assert!(hal.close(owner.session)); // imported storage must survive its exporter
    w.clear();
    w.texture_create(TEX, usage::SAMPLED | usage::RENDER_TARGET, format::RGBA8, 4, 4, [1, 1], Attr::default());
    let vertices: Vec<u8> = [-1.0f32, -1.0, 0.0, 1.0, 3.0, -1.0, 0.0, 1.0, -1.0, 3.0, 0.0, 1.0]
        .into_iter().flat_map(f32::to_le_bytes).collect();
    w.buffer_create(VERTEX, buffer_kind::VERTEX, vertices.len() as u64, Attr::default());
    w.buffer_update(VERTEX, 0, &vertices);
    w.buffer_create(INDEX, buffer_kind::INDEX, 6, Attr::default());
    w.buffer_update(INDEX, 0, &[0, 0, 1, 0, 2, 0]);
    let blob = CmdWriter::pipeline_blob(PipelineDesc { outputs: 1, ..Default::default() }, &sampled_shader(),
        &[u32::MAX, u32::MAX, u32::MAX, u32::MAX, u32::MAX, 1], &[16]);
    w.pipeline_create(PIPE, dialect::SPIRV, Attr::default(), &blob);
    hal.submit(&w.buf());
    until(&hal, reader.session, |e| matches!(e, HalEvent::PipelineReady { pipeline } if pipeline == PIPE));
    let deadline = Instant::now() + Duration::from_secs(30);
    let mut frame = 0;
    loop {
        assert!(Instant::now() < deadline, "DMA-BUF sampling pipeline did not become drawable");
        let before = hal.with_world(|world| world.session(reader.session).unwrap().stats);
        frame += 1;
        w.clear(); w.frame_begin(frame, FrameMeta::default());
        w.pass(pass(TEX, 4, 4, [0.0; 4]));
        let mut d = draw(); d.tex = w.put_ids(&[source]); w.draw(d);
        w.frame_end(TEX, target::TEXTURE); hal.submit(&w.buf());
        frame_done(&hal, reader.session, frame);
        let after = hal.with_world(|world| world.session(reader.session).unwrap().stats);
        assert_eq!(after.bad_args, 0);
        if before.skipped_draws == after.skipped_draws { break; }
    }
    w.clear(); w.texture_readback(TEX, 41, [0, 0, 4, 4]); hal.submit(&w.buf());
    assert_eq!(pixels(&hal, reader.session, 41), expected);
    assert!(hal.close(reader.session));
}

/// A program that goes takes its descriptor pools with it: live edits and restarts replace programs
/// for as long as the device lives, and a batch slot keeps a pool per program for the next frames.
/// The programs take turns between two shapes: a layout's handle may come back for the other shape,
/// and a pool of the old shape would not serve it, so each turn's pixels are checked.
#[cfg(target_os = "linux")]
#[test]
fn programs_that_go_leave_no_descriptor_pools() {
    const TURNS: u32 = 40;
    let (hal, info) = open();
    let sid = info.session;
    resources(&hal, sid);
    let source = Id::new(2, 1);
    let mut w = CmdWriter::new(sid);
    w.texture_create(source, usage::SAMPLED, format::RGBA8, 1, 1, [1, 1], Attr::default());
    w.texture_update(source, 0, [0, 0, 1, 1], 0, &[0, 255, 0, 255]);
    w.pipeline_destroy(PIPE);
    hal.submit(&w.buf());
    let bindings = |textures| [u32::MAX, u32::MAX, u32::MAX, u32::MAX, u32::MAX, textures];
    let plain = CmdWriter::pipeline_blob(PipelineDesc { outputs: 1, ..Default::default() }, &shader(), &bindings(0), &[16]);
    let sampled = CmdWriter::pipeline_blob(PipelineDesc { outputs: 1, ..Default::default() }, &sampled_shader(), &bindings(1), &[16]);
    let mut frame = 0;
    for turn in 0..TURNS {
        let (blob, color) = if turn % 2 == 0 { (&plain, [255, 255, 255, 255]) } else { (&sampled, [0, 255, 0, 255]) };
        let id = Id::new(PIPE.index, PIPE.gen + 1 + turn);
        let mut w = CmdWriter::new(sid);
        w.pipeline_create(id, dialect::SPIRV, Attr::default(), blob);
        hal.submit(&w.buf());
        until(&hal, sid, |e| matches!(e, HalEvent::PipelineReady { pipeline } if pipeline == id));
        loop {
            frame += 1;
            let before = hal.with_world(|world| world.session(sid).unwrap().stats);
            w.clear();
            w.frame_begin(frame, FrameMeta::default());
            w.pass(pass(TEX, 32, 32, [0.0, 0.0, 0.0, 1.0]));
            let mut d = draw();
            d.pipeline = id;
            if turn % 2 == 1 { d.tex = w.put_ids(&[source]); }
            w.draw(d);
            w.frame_end(TEX, target::TEXTURE);
            hal.submit(&w.buf());
            frame_done(&hal, sid, frame);
            let after = hal.with_world(|world| world.session(sid).unwrap().stats);
            assert_eq!(after.bad_args, 0);
            if before.skipped_draws == after.skipped_draws { break; }
        }
        w.clear();
        w.texture_readback(TEX, turn + 1, [0, 0, 32, 32]);
        w.pipeline_destroy(id);
        hal.submit(&w.buf());
        let image = pixels(&hal, sid, turn + 1);
        assert_eq!(&image[(27 * 32 + 16) * 4..][..4], &color, "turn {turn}");
    }
    // (the row is written at a frame, at most every 250 ms)
    std::thread::sleep(Duration::from_millis(300));
    frame += 1;
    let mut w = CmdWriter::new(sid);
    w.frame_begin(frame, FrameMeta::default());
    w.pass(pass(TEX, 32, 32, [0.0; 4]));
    w.frame_end(TEX, target::TEXTURE);
    hal.submit(&w.buf());
    frame_done(&hal, sid, frame);
    let kept = hal.with_world(|world| world.session(makepad_hal::session::HOST).unwrap().ledger.get(Kind::Backend, makepad_hal::ledger::Pool::DescriptorPools as u32).map_or(0, |row| row.objects));
    assert!(kept <= 8, "descriptor pools kept after {TURNS} programs: {kept}");
    assert!(hal.close(sid));
}

#[test]
fn offscreen_two_passes_three_draws_and_timestamp() {
    let (hal, info) = open();
    resources(&hal, info.session);
    let (_, ns) = rendered(&hal, info.session, TEX, target::TEXTURE, [32, 32], 1);
    if info.flags & info_flags::GPU_TIMESTAMPS != 0 { assert!(ns > 0); }
    else { eprintln!("SKIP timestamp assertion: graphics queue has no timestamp bits"); }
    let mut w = CmdWriter::new(info.session);
    w.texture_readback(TEX, 1, [0, 0, 32, 32]); hal.submit(&w.buf());
    let image = pixels(&hal, info.session, 1);
    // the triangle's base (clip y = -1) is the bottom of the target: row 0 is the top (the Y law)
    for x in [5, 16, 26] { assert_eq!(&image[(27 * 32 + x) * 4..][..4], &[255; 4]); }
    for x in [5, 26] { assert_eq!(&image[(2 * 32 + x) * 4..][..4], &[0, 0, 0, 255]); }
    assert!(hal.close(info.session));
}

/// Passes through clip-space vertices and sums the first vec4 of each bound uniform block.
fn uniform_color_shader(blocks: u32) -> Vec<u8> {
    let mut ir = IrModule::new();
    let vec4 = ir.vec_ty(4, IrScalar::F32);
    let block_type = ir.synthetic_struct("PassColor", vec![IrField { name: Default::default(), ty: vec4 }]);
    let mut vertex = IrFunction::new("vertex_main".into(), TY_VOID);
    vertex.entry = Some(IrEntry { stage: IrStage::Vertex,
        inputs: vec![IrEntryIo { name: "geometry".into(), ty: vec4, binding: IrIoBinding::Location(0) }],
        outputs: vec![IrEntryIo { name: "position".into(), ty: vec4, binding: IrIoBinding::Builtin(IrBuiltinIo::Position) }] });
    let input = vertex.expr(ExprKind::EntryIn(0), vec4);
    let output = vertex.expr(ExprKind::EntryOut(0), vec4);
    vertex.body.extend([Stmt::Assign(output, input), Stmt::Return(NO_EXPR)]);
    let mut fragment = IrFunction::new("fragment_main".into(), TY_VOID);
    fragment.entry = Some(IrEntry { stage: IrStage::Fragment, inputs: Vec::new(),
        outputs: vec![IrEntryIo { name: "color".into(), ty: vec4, binding: IrIoBinding::Location(0) }] });
    let mut color = None;
    for binding in 0..blocks {
        let name = makepad_shader::makepad_live_id::LiveId(u64::from(binding) + 1);
        let block = ir.global(IrGlobalKind::Io(IrIo::UniformBuffer), name, block_type);
        ir.globals[block as usize].binding = Some(binding);
        let global = fragment.expr(ExprKind::Global(block), block_type);
        let value = fragment.expr(ExprKind::Field(global, 0), vec4);
        color = Some(match color {
            Some(sum) => fragment.expr(ExprKind::Binary(BinOp::Add, sum, value), vec4),
            None => value,
        });
    }
    let output = fragment.expr(ExprKind::EntryOut(0), vec4);
    fragment.body.extend([Stmt::Assign(output, color.unwrap()), Stmt::Return(NO_EXPR)]);
    ir.functions.extend([vertex, fragment]);
    SpirvPipeline { vertex: ir_to_spirv(&ir, 0, false).unwrap(), fragment: ir_to_spirv(&ir, 1, false).unwrap(),
        texture_base: blocks, sampler_base: blocks, depth_binding: u32::MAX, instance_binding: u32::MAX,
        pick_binding: u32::MAX, pick_texture_base: u32::MAX, textures: Vec::new(), samplers: Vec::new(), sampler_textures: Vec::new(), xr_vertex: Vec::new(), xr_fragment: Vec::new() }.encode()
}

/// An MSAA pass (`Pass::samples`: 4) draws four samples a pixel and resolves them into its
/// attachments: a slanted edge leaves pixels a quarter, a half and three quarters covered, and no
/// other shade. Two passes side by side, as the eyes of an XR frame, both with depth, the second
/// loading what the first left (their multisampled images are kept, `exec::twins_kept`): the
/// first's half keeps its picture through the second's resolve. Then the same target as one pass
/// with two views (`Pass::view_rects`), its multisampled images transient (resolved, never
/// stored): each half shows its own view's block of the pass uniforms, resolved from four
/// samples; the triangle reaches half a view past its view's left edge and nothing of a view
/// lands in the other half; a frame drawn again reads the same (nothing rests on samples stored
/// before). No draw is left out.
#[test]
fn an_msaa_pass_resolves_four_samples_and_a_loading_pass_or_a_second_view_continues_it() {
    const TARGET: Id = Id::new(5, 1);
    const DEPTH: Id = Id::new(6, 1);
    const TRI: Id = Id::new(5, 1);
    const TRI_INDEX: Id = Id::new(6, 1);
    const VIEW_PIPE: Id = Id::new(5, 1);
    let (hal, info) = open();
    assert!(info.msaa & 4 != 0, "the GPU has 4 samples a pixel, and the HAL says so (msaa {:#b})", info.msaa);
    let sid = info.session;
    resources(&hal, sid);
    let mut w = CmdWriter::new(sid);
    w.texture_create(TARGET, usage::RENDER_TARGET | usage::SAMPLED, format::RGBA8, 16, 8, [1, 1], Attr::default());
    w.texture_create(DEPTH, usage::RENDER_TARGET, format::DEPTH32F, 16, 8, [1, 1], Attr::default());
    // a triangle at each view's top left whose long edge is not at 45 degrees, from half a view
    // left of the view (clip x -2)
    let tri: Vec<u8> = [-2.0f32, 1.0, 0.0, 1.0, 1.0, 1.0, 0.0, 1.0, -2.0, -0.4, 0.0, 1.0].into_iter().flat_map(f32::to_le_bytes).collect();
    w.buffer_create(TRI, buffer_kind::VERTEX, tri.len() as u64, Attr::default());
    w.buffer_update(TRI, 0, &tri);
    w.buffer_create(TRI_INDEX, buffer_kind::INDEX, 6, Attr::default());
    w.buffer_update(TRI_INDEX, 0, &[0, 0, 1, 0, 2, 0]);
    let blob = CmdWriter::pipeline_blob(PipelineDesc { outputs: 1, ..Default::default() }, &uniform_color_shader(1),
        &[u32::MAX, 0, u32::MAX, u32::MAX, u32::MAX, 0], &[16]);
    w.pipeline_create(VIEW_PIPE, dialect::SPIRV, Attr::default(), &blob);
    hal.submit(&w.buf());
    until(&hal, sid, |e| matches!(e, HalEvent::PipelineReady { pipeline } if pipeline == VIEW_PIPE));
    let tri_draw = |pipeline: Id| Draw { pipeline, vb: TRI, ib: TRI_INDEX, index: [0, 3], inst: Inst::none(1), scissor: [f32::NAN; 4], ..Default::default() };
    let eye_pass = |eye: usize| {
        let load = if eye == 0 { pass_load::CLEAR } else { pass_load::LOAD };
        Pass { color: [TARGET, Id::NONE, Id::NONE, Id::NONE], depth: DEPTH, load: [load; 5], clear: [[0.0, 0.0, 0.0, 1.0]; 4], clear_depth: 1.0,
            viewport: [8.0 * eye as f32, 0.0, 8.0, 8.0], dpi: 1.0, samples: 4, ..Default::default() }
    };
    let read = |w: &mut CmdWriter, n: u64, req: u32| -> Vec<[u8; 4]> {
        hal.submit(&w.buf());
        frame_done(&hal, sid, n);
        w.clear();
        w.texture_readback(TARGET, req, [0, 0, 16, 8]);
        hal.submit(&w.buf());
        pixels(&hal, sid, req).chunks(4).map(|p| [p[0], p[1], p[2], p[3]]).collect()
    };
    let quarters = |px: &[[u8; 4]], channel: usize, what: &str| {
        for (k, p) in px.iter().enumerate() {
            let q = p[channel] as f32 * 4.0 / 255.0;
            assert!((q - q.round()).abs() * 255.0 / 4.0 <= 1.5, "{what}: pixel ({}, {}) {p:?}: not a quarter's step of coverage, so not 4 samples a pixel", k % 16, k / 16);
        }
    };
    let half_holds = |px: &[[u8; 4]], half: usize, channel: usize, what: &str| {
        let at = |x: usize, y: usize| px[y * 16 + half * 8 + x][channel];
        let edge = (0..8).flat_map(|y| (0..8).map(move |x| (x, y))).filter(|&(x, y)| at(x, y) != 0 && at(x, y) != 255).count();
        assert!(at(0, 0) == 255 && at(7, 7) == 0, "{what}: half {half} holds its triangle (corner {} and {}): {px:?}", at(0, 0), at(7, 7));
        assert!(edge >= 4, "{what}: half {half}'s edge is resolved from its samples: {edge} pixels part covered, {px:?}");
    };
    // the two passes: the first frames ask for the four-sample states (drawn single sampled meanwhile)
    let mut warm = 0;
    let two_passes = loop {
        warm += 1;
        w.clear();
        w.frame_begin(warm, FrameMeta::default());
        for eye in 0..2 {
            w.pass(eye_pass(eye));
            w.draw(tri_draw(PIPE));
        }
        w.frame_end(TARGET, target::TEXTURE);
        let px = read(&mut w, warm, warm as u32);
        let stats = hal.with_world(|wd| wd.session(sid).unwrap().stats);
        if px.iter().any(|p| p[0] != 0 && p[0] != 255) || warm == 20 {
            assert_eq!(stats.skipped_draws, 0, "no draw was left out while the four-sample state compiled");
            break px;
        }
    };
    quarters(&two_passes, 0, "two passes");
    for half in 0..2 { half_holds(&two_passes, half, 0, "two passes"); }
    // one pass, two views: the left view's block red, the right's green; drawn until its
    // pipeline's four-sample state is in, then once more
    let mut views: Vec<Vec<[u8; 4]>> = Vec::new();
    for n in warm + 1.. {
        let resolved = views.last().is_some_and(|px| px.iter().any(|p| p[0] != 0 && p[0] != 255));
        if (resolved && views.len() >= 2 && views[views.len() - 2].iter().any(|p| p[0] != 0 && p[0] != 255)) || n == warm + 20 {
            break;
        }
        w.clear();
        w.frame_begin(n, FrameMeta::default());
        let red = [1.0, 0.0, 0.0, 1.0].map(f32::to_ne_bytes);
        let green = [0.0, 1.0, 0.0, 1.0].map(f32::to_ne_bytes);
        let (uniforms, uniform_stride) = w.put_pass_views_uniforms(&[red.as_flattened(), green.as_flattened()]);
        let view_rects = w.put_rects(&[[0.0, 0.0, 8.0, 8.0], [8.0, 0.0, 8.0, 8.0]]);
        w.pass(Pass { color: [TARGET, Id::NONE, Id::NONE, Id::NONE], depth: DEPTH, load: [pass_load::CLEAR; 5], clear: [[0.0, 0.0, 0.0, 1.0]; 4], clear_depth: 1.0,
            viewport: [0.0, 0.0, 16.0, 8.0], dpi: 1.0, samples: 4, uniforms, uniform_stride, view_rects, ..Default::default() });
        w.draw(tri_draw(VIEW_PIPE));
        w.frame_end(TARGET, target::TEXTURE);
        views.push(read(&mut w, n, n as u32));
    }
    let px = &views[views.len() - 1];
    for (k, p) in px.iter().enumerate() {
        let other = if k % 16 < 8 { p[1] } else { p[0] };
        assert_eq!(other, 0, "views: pixel ({}, {}) {p:?}: the other view's colour landed in this half", k % 16, k / 16);
    }
    quarters(px, 0, "views, red");
    quarters(px, 1, "views, green");
    half_holds(px, 0, 0, "views");
    half_holds(px, 1, 1, "views");
    assert!(views.len() >= 2 && views[views.len() - 2] == views[views.len() - 1], "the frame drawn again reads the same: nothing rests on samples stored before");
    let stats = hal.with_world(|wd| wd.session(sid).unwrap().stats);
    assert_eq!((stats.skipped_draws, stats.bad_args), (0, 0), "every draw was drawn and the views were taken");
    assert!(hal.close(sid));
}

#[test]
fn cleared_target_readback_is_exact() {
    let (hal, info) = open();
    let mut w = CmdWriter::new(info.session);
    w.texture_create(TEX, usage::RENDER_TARGET | usage::SAMPLED, format::RGBA8, 7, 5, [1, 1], Attr::default());
    w.frame_begin(1, FrameMeta::default());
    w.pass(pass(TEX, 7, 5, [17.0 / 255.0, 34.0 / 255.0, 51.0 / 255.0, 1.0]));
    w.frame_end(TEX, target::TEXTURE); hal.submit(&w.buf());
    frame_done(&hal, info.session, 1);
    w.clear(); w.texture_readback(TEX, 2, [0, 0, 7, 5]); hal.submit(&w.buf());
    assert_eq!(pixels(&hal, info.session, 2), [17, 34, 51, 255].repeat(35));
    assert!(hal.close(info.session));
}

/// The last session closing with frames still on the GPU: the close runs the backend's queue
/// workers out (their batches free buffers and descriptor pools), so the process can exit
/// without those frees racing the driver's exit handlers -- the test binary exits right after.
#[test]
fn closing_the_last_session_with_frames_in_flight() {
    let (hal, info) = open();
    resources(&hal, info.session);
    let (frame, _) = rendered(&hal, info.session, TEX, target::TEXTURE, [32, 32], 1);
    let mut w = CmdWriter::new(info.session);
    for f in frame + 1..frame + 9 {
        w.clear();
        w.frame_begin(f, FrameMeta::default());
        w.pass(pass(TEX, 32, 32, [0.0, 0.0, 0.0, 1.0]));
        w.draw(draw());
        w.frame_end(TEX, target::TEXTURE);
        hal.submit(&w.buf());
    }
    let start = Instant::now();
    assert!(hal.close(info.session));
    assert!(start.elapsed() < Duration::from_secs(6), "closing waited for the workers longer than their limits");
}

/// A device loss (simulated: a new device is made on the same GPU, as after the driver's
/// VK_ERROR_DEVICE_LOST) keeps every id: the session hears `DeviceLost { 1 }` once, then
/// `DeviceReset { 2 }`, the pipeline answers ready again, the buffers take their contents again
/// under the same ids and the same frames render the same pixels (a texture and a window, read
/// back by a snapshot in the window frame's own batch); the ledger is unchanged and nothing
/// counts as stale or bad.
#[test]
fn device_reset_keeps_ids_and_renders_again() {
    let (hal, info) = open();
    let sid = info.session;
    resources(&hal, sid);
    let mut w = CmdWriter::new(sid);
    w.window_create(WINDOW, window_kind::NORMAL, Id::NONE, [0.0, 0.0, 32.0, 32.0], false);
    hal.submit(&w.buf());
    let (frame, _) = rendered(&hal, sid, TEX, target::TEXTURE, [32, 32], 1);
    let (frame, _) = rendered(&hal, sid, WINDOW, target::WINDOW | target::SNAPSHOT, [32, 32], frame + 1);
    w.clear();
    w.texture_readback(TEX, 1, [0, 0, 32, 32]);
    hal.submit(&w.buf());
    let before = pixels(&hal, sid, 1);
    w.clear();
    w.snapshot(WINDOW, 2);
    hal.submit(&w.buf());
    let window_before = pixels(&hal, sid, 2);
    let rows = ledger(&hal, sid);

    hal.simulate_device_loss();
    let deadline = Instant::now() + Duration::from_secs(60);
    let mut store = EventStore::new(sid, 64, 65536);
    let (mut lost, mut reset, mut ready) = (Vec::new(), None, false);
    while !(reset.is_some() && ready) {
        assert!(Instant::now() < deadline, "no device reset");
        let mut buf = store.buf();
        let n = hal.pump(10_000_000, &mut buf);
        for (_, event) in store.reader(n, buf.arena_len) {
            match event {
                HalEvent::DeviceLost { generation, .. } => {
                    assert!(reset.is_none(), "DeviceLost after DeviceReset");
                    lost.push(generation);
                }
                HalEvent::DeviceReset { generation } => {
                    assert!(!lost.is_empty(), "DeviceReset without DeviceLost");
                    reset = Some(generation);
                }
                HalEvent::PipelineReady { pipeline } if reset.is_some() && pipeline == PIPE => ready = true,
                HalEvent::PipelineFailed { log, .. } => panic!("pipeline: {}", String::from_utf8_lossy(log)),
                _ => {}
            }
        }
    }
    assert_eq!((lost, reset), (vec![1], Some(2)), "DeviceLost once, then DeviceReset");
    assert_eq!(hal.with_world(|w| w.device_generation), 2);

    // contents are the app's to send again: the same ids, no creates
    let vertices: Vec<u8> = [-1.0f32, -1.0, 0.0, 1.0, 1.0, -1.0, 0.0, 1.0, 0.0, 1.0, 0.0, 1.0].into_iter().flat_map(f32::to_le_bytes).collect();
    w.clear();
    w.buffer_update(VERTEX, 0, &vertices);
    w.buffer_update(INDEX, 0, &[0, 0, 1, 0, 2, 0]);
    hal.submit(&w.buf());
    let (frame, _) = rendered(&hal, sid, TEX, target::TEXTURE, [32, 32], frame + 1);
    rendered(&hal, sid, WINDOW, target::WINDOW | target::SNAPSHOT, [32, 32], frame + 1);
    w.clear();
    w.texture_readback(TEX, 3, [0, 0, 32, 32]);
    hal.submit(&w.buf());
    assert_eq!(pixels(&hal, sid, 3), before, "the texture renders the same pixels on the new device");
    w.clear();
    w.snapshot(WINDOW, 4);
    hal.submit(&w.buf());
    assert_eq!(pixels(&hal, sid, 4), window_before, "the window renders the same pixels on the new device");
    assert_eq!(&before[(27 * 32 + 16) * 4..][..4], &[255; 4]);
    assert_eq!(ledger(&hal, sid), rows);
    let stats = hal.with_world(|w| w.session(sid).unwrap().stats);
    assert_eq!((stats.bad_args, stats.stale_ids), (0, 0));
    assert!(hal.close(sid));
}

fn ledger(hal: &Hal, sid: u32) -> Vec<(Kind, u32, u32, u64)> {
    hal.with_world(|w| {
        let mut rows: Vec<_> = w.session(sid).unwrap().ledger.entries().filter(|r| r.kind != Kind::Window)
            .map(|r| (r.kind, r.index, r.gen, r.bytes)).collect();
        rows.sort(); rows
    })
}

#[test]
fn session_close_frees_exactly_its_ledger() {
    let (hal, info) = open();
    let other = hal.open(&OpenReq { backend: backend_id::VULKAN, ..Default::default() }).session;
    resources(&hal, info.session); resources(&hal, other);
    let own = ledger(&hal, info.session); let survivor = ledger(&hal, other);
    assert_eq!(own.len(), 4); assert_eq!(survivor.len(), 4);
    let total = hal.with_world(|w| Kind::ALL.into_iter().map(|k| w.count(k)).sum::<usize>());
    assert!(hal.close(info.session));
    assert!(hal.with_world(|w| w.session(info.session).is_none()));
    assert_eq!(ledger(&hal, other), survivor);
    assert_eq!(hal.with_world(|w| Kind::ALL.into_iter().map(|k| w.count(k)).sum::<usize>()), total - own.len());
    assert_eq!(hal.backend_inits(), 1);
    assert!(hal.close(other));
}

#[test]
fn swapchainless_resize_keeps_textures_buffers_and_pipelines() {
    let (hal, info) = open();
    resources(&hal, info.session);
    let mut w = CmdWriter::new(info.session);
    w.window_create(WINDOW, window_kind::NORMAL, Id::NONE, [0.0, 0.0, 32.0, 32.0], false); hal.submit(&w.buf());
    let (frame, _) = rendered(&hal, info.session, WINDOW, target::WINDOW, [32, 32], 1);
    let retained = ledger(&hal, info.session);
    w.clear(); w.window_geom(WINDOW, [0.0, 0.0, 80.0, 48.0]); hal.submit(&w.buf());
    rendered(&hal, info.session, WINDOW, target::WINDOW, [80, 48], frame + 1);
    assert_eq!(ledger(&hal, info.session), retained);
    assert_eq!(hal.backend_inits(), 1);
    w.clear(); w.snapshot(WINDOW, 3); hal.submit(&w.buf());
    let image = pixels(&hal, info.session, 3);
    assert_eq!(image.len(), 80 * 48 * 4);
    assert_eq!(&image[(24 * 80 + 40) * 4..][..4], &[255; 4]);
    // The same retained pipeline and geometry also still render the pre-resize texture.
    rendered(&hal, info.session, TEX, target::TEXTURE, [32, 32], frame + 100);
    assert!(hal.close(info.session));
}

const UPLOAD: Id = Id::new(2, 1);

/// One frame that first uploads `bytes` into UPLOAD (the upload batch the frame flushes) and
/// then draws into TEX; returns once the frame is done (its batches' arenas are back by then).
fn upload_frame(hal: &Hal, sid: u32, frame: u64, size: [u32; 2], uploads: &[Vec<u8>]) {
    let mut w = CmdWriter::new(sid);
    for bytes in uploads { w.texture_update(UPLOAD, 0, [0, 0, size[0], size[1]], 0, bytes); }
    w.frame_begin(frame, FrameMeta::default());
    w.pass(pass(TEX, 32, 32, [0.0, 0.0, 0.0, 1.0]));
    w.draw(draw());
    w.frame_end(TEX, target::TEXTURE);
    hal.submit(&w.buf());
    frame_done(hal, sid, frame);
    assert_eq!(hal.with_world(|w| w.session(sid).unwrap().stats.bad_args), 0);
}

fn arena_allocs(hal: &Hal, sid: u32) -> u64 { hal.with_world(|w| w.session(sid).unwrap().stats.arena_allocs) }

/// An RGBA8 image of `size` whose rows differ (a misplaced copy offset shows) and whose `n`
/// differs from the uploads before it.
fn rows(size: [u32; 2], n: u64) -> Vec<u8> {
    (0..size[1] as u64).flat_map(|y| std::iter::repeat_n(((y + 3 * n) % 251) as u8, size[0] as usize * 4)).collect()
}

/// Reads back the last 16 rows' first 16 pixels of UPLOAD (the end of the upload: the arena's
/// last bytes) and checks them against `expect`.
fn check_tail(hal: &Hal, sid: u32, req: u32, size: [u32; 2], expect: &[u8]) {
    let mut w = CmdWriter::new(sid);
    w.texture_readback(UPLOAD, req, [0, size[1] - 16, 16, 16]); hal.submit(&w.buf());
    let got = pixels(hal, sid, req);
    let row = size[0] as usize * 4;
    let want: Vec<u8> = (size[1] as usize - 16..size[1] as usize).flat_map(|y| expect[y * row..][..64].to_vec()).collect();
    assert!(got == want, "the readback is not the newest upload");
}

/// Frames with the same upload volume reuse the upload arenas of the frames before them: after
/// a warm-up no frame allocates one (an allocation is a vkAllocateMemory + map; NVIDIA spent
/// whole frames in it when every frame with more than a small spare's bytes made a new one).
/// Reused arenas carry the previous frames' bytes: the readback shows the newest upload.
#[test]
fn steady_upload_frames_allocate_no_arenas() {
    let (hal, info) = open();
    let sid = info.session;
    resources(&hal, sid);
    let size = [1024, 512]; // 2 MiB a frame
    let mut w = CmdWriter::new(sid);
    w.texture_create(UPLOAD, usage::SAMPLED, format::RGBA8, size[0], size[1], [1, 1], Attr::default());
    hal.submit(&w.buf());
    let (first, _) = rendered(&hal, sid, TEX, target::TEXTURE, [32, 32], 1);
    let fill = |i: u64| rows(size, i);
    for f in first + 1..first + 5 { upload_frame(&hal, sid, f, size, &[fill(f)]); }
    let warm = arena_allocs(&hal, sid);
    assert!(warm > 0, "the first upload frames allocate their arenas");
    let last = first + 25;
    for f in first + 5..=last { upload_frame(&hal, sid, f, size, &[fill(f)]); }
    assert_eq!(arena_allocs(&hal, sid), warm, "steady frames allocated upload arenas");
    check_tail(&hal, sid, 7, size, &fill(last));
    assert!(hal.close(sid));
}

#[test]
fn a_live_windows_last_upload_survives_idle() {
    let _device = DEVICE_TESTS.write().unwrap();
    let (hal, info) = open_device();
    let sid = info.session;
    hal.clock_advance(0);
    let mut w = CmdWriter::new(sid);
    w.window_create(WINDOW, window_kind::NORMAL, Id::NONE, [0.0, 0.0, 32.0, 32.0], false);
    w.texture_create(TEX, usage::RENDER_TARGET | usage::SAMPLED, format::RGBA8, 256, 256, [1, 1], Attr::default());
    hal.submit(&w.buf());
    let snapshot = || hal.with_world(|world| {
        let bytes = world.session(makepad_hal::session::HOST).unwrap().ledger
            .get(Kind::Backend, ledger::Pool::UploadArena as u32).map_or(0, |row| row.bytes);
        (world.session(sid).unwrap().stats.arena_creates, bytes)
    });
    let (start, base_bytes) = snapshot();
    let mut events = EventStore::new(sid, 16, 1024);
    let mut settle = |creates| {
        let deadline = Instant::now() + Duration::from_secs(2);
        while snapshot().0 < creates {
            assert!(Instant::now() < deadline, "the upload-arena make-ahead must finish");
            hal.pump(1_000_000, &mut events.buf());
        }
    };

    // Seed two equal-sized arenas. The readback waits for the upload's arena to return,
    // and the counter waits for its spare. The ledger gives their actual allocation size.
    w.clear();
    w.texture_update(TEX, 0, [0, 0, 1, 1], 0, &[255; 4]);
    w.texture_readback(TEX, 1, [0, 0, 1, 1]);
    hal.submit(&w.buf());
    assert_eq!(pixels(&hal, sid, 1), [255; 4], "the seed upload must complete before its arena is reused");
    settle(start + 2);
    let arena_bytes = (snapshot().1 - base_bytes) / 2;
    let frame = |w: &mut CmdWriter, n, id, kind| {
        w.frame_begin(n, FrameMeta::default());
        w.pass(pass(if kind == target::WINDOW { Id::NONE } else { id }, 32, 32, [0.0; 4]));
        w.frame_end(id, kind);
        hal.submit(&w.buf());
        frame_done(&hal, sid, n);
        w.clear();
    };
    // The texture frame fills both arenas. The window can reuse one, leaving at least
    // one arena used only by the texture frame.
    w.clear();
    let tile = vec![255; 256 * 256 * 4];
    for _ in 0..2 { w.texture_update(TEX, 0, [0, 0, 256, 256], 0, &tile); }
    frame(&mut w, 1, TEX, target::TEXTURE);
    settle(start + 3);
    let window_frame = |w: &mut CmdWriter, n| {
        w.texture_update(TEX, 0, [0, 0, 1, 1], 0, &[255; 4]);
        frame(w, n, WINDOW, target::WINDOW);
    };
    window_frame(&mut w, 2);
    let both_bytes = snapshot().1;
    let mut idle = || {
        hal.clock_advance(8_000_000_000);
        hal.pump(0, &mut events.buf());
    };
    idle();
    let (warm, kept_bytes) = snapshot();
    assert!(base_bytes < kept_bytes && kept_bytes < both_bytes, "idle must release texture-frame bytes and retain window-frame bytes");
    assert_eq!(kept_bytes - base_bytes, arena_bytes, "only the window frame's single arena survives idle");
    window_frame(&mut w, 3);
    assert_eq!(snapshot(), (warm, kept_bytes), "the first window frame after idle reuses its arena without making another");
    idle();
    assert_eq!(snapshot(), (warm, kept_bytes), "the resumed window keeps its arena while it remains live");

    w.window_close(WINDOW);
    hal.submit(&w.buf());
    idle();
    assert_eq!(snapshot(), (warm, base_bytes), "closing the window releases its arena while the texture is still live");
    hal.clock_real();
    assert!(hal.close(sid), "the test session closes");
}

/// A steady clear uses one slot. At each burst the frame-completion batch must return from its
/// callback before it can give its slot back. The callback waits until the clear is submitted,
/// so both batches hold a slot even if the GPU has already finished the first one. Between the
/// bursts the clears go on for longer than a reset slot may idle (5.5 s of the HAL clock, moved
/// by the test): an app that keeps submitting goes round all its slots, so the second burst
/// finds the first one's slot.
#[cfg(target_os = "linux")]
#[test]
fn recurring_bursts_reuse_their_batch_slot() {
    let (hal, info) = open();
    let sid = info.session;
    let mut w = CmdWriter::new(sid);
    w.texture_create(TEX, usage::RENDER_TARGET, format::RGBA8, 1, 1, [1, 1], Attr::default());
    hal.submit(&w.buf());
    let mut frame = 0;
    let mut submit_clear = || {
        frame += 1;
        w.clear();
        w.frame_begin(frame, FrameMeta::default());
        w.pass(pass(TEX, 1, 1, [0.0; 4]));
        w.frame_end(TEX, target::TEXTURE);
        hal.submit(&w.buf());
        frame
    };
    let slots_made = || hal.with_world(|world| world.session(sid).unwrap().stats.batch_slots_made);
    // HAL time stops following the real clock; the steady stretch below moves it
    hal.clock_advance(0);
    frame_done(&hal, sid, submit_clear());
    let steady = slots_made();
    assert_eq!(steady, 1, "the steady frame should make one batch slot");
    for burst in 1..=2 {
        if burst > 1 {
            for _ in 0..11 {
                hal.clock_advance(500_000_000);
                frame_done(&hal, sid, submit_clear());
            }
        }
        let (at_completion, release) = std::sync::mpsc::sync_channel(0);
        let mut completion = hal.frame_completion(sid, std::sync::Arc::new(move || { let _ = at_completion.send(()); })).unwrap();
        let frame = submit_clear();
        release.recv_timeout(Duration::from_secs(2)).expect("the burst's completion callback");
        frame_done(&hal, sid, frame);
        assert!(matches!(completion.poll(), Some(Ok(_))), "the burst's completion batch failed");
        if burst == 1 {
            assert_eq!(slots_made(), steady + 1, "the first burst should make one extra batch slot");
        } else {
            assert_eq!(slots_made(), steady + 1, "burst {burst} rebuilt a batch slot after 5.5 s of steady frames");
        }
    }
    hal.clock_real();
    assert!(hal.close(sid));
}

/// Every pass keeps its framebuffer for the frames after it, however many passes a frame has: a
/// frame of 40 passes into 40 targets makes their framebuffers once, and the same frame drawn
/// again makes none. (A cache capped at 32 made every one of them again on every frame: a 3D
/// view's shadow, AO and bloom chains are more passes than that.)
#[test]
fn a_frame_of_many_passes_makes_no_framebuffers_the_second_time() {
    let (hal, info) = open();
    let sid = info.session;
    resources(&hal, sid);
    let targets: Vec<Id> = (0..40).map(|i| Id::new(100 + i, 1)).collect();
    let mut w = CmdWriter::new(sid);
    for &t in &targets { w.texture_create(t, usage::RENDER_TARGET | usage::SAMPLED, format::RGBA8, 16, 16, [1, 1], Attr::default()); }
    hal.submit(&w.buf());
    let stats = |hal: &Hal| hal.with_world(|w| w.session(sid).unwrap().stats);
    let frame = |hal: &Hal, f: u64| {
        let mut w = CmdWriter::new(sid);
        w.frame_begin(f, FrameMeta::default());
        for &t in &targets { w.pass(pass(t, 16, 16, [0.0, 0.0, 0.0, 1.0])); w.draw(draw()); }
        w.frame_end(targets[0], target::TEXTURE);
        hal.submit(&w.buf());
        frame_done(hal, sid, f);
    };
    let before = stats(&hal).framebuffers_made;
    frame(&hal, 1);
    let first = stats(&hal);
    assert_eq!(first.bad_args, 0);
    assert!(first.framebuffers_made - before >= targets.len() as u64, "the first frame makes a framebuffer per target");
    frame(&hal, 2);
    let second = stats(&hal);
    assert_eq!(second.passes - first.passes, targets.len() as u64, "the second frame drew every pass");
    assert_eq!(second.framebuffers_made, first.framebuffers_made, "the second frame made framebuffers again");
    assert!(hal.close(sid));
}

/// A frame whose uploads exceed what the pool keeps (and the largest arena a batch asks for)
/// spreads them over several arenas and still lands every byte; the steady frames after it
/// allocate nothing again.
#[test]
fn a_frame_larger_than_the_arena_pool_still_uploads() {
    let (hal, info) = open();
    let sid = info.session;
    resources(&hal, sid);
    let size = [2048, 2048]; // 16 MiB an upload, 80 MiB in the big frame
    let mut w = CmdWriter::new(sid);
    w.texture_create(UPLOAD, usage::SAMPLED, format::RGBA8, size[0], size[1], [1, 1], Attr::default());
    hal.submit(&w.buf());
    let (first, _) = rendered(&hal, sid, TEX, target::TEXTURE, [32, 32], 1);
    let fill = |i: u64| rows(size, i);
    let big: Vec<Vec<u8>> = (1..=5).map(fill).collect();
    upload_frame(&hal, sid, first + 1, size, &big);
    check_tail(&hal, sid, 8, size, &fill(5));
    for f in first + 2..first + 5 { upload_frame(&hal, sid, f, size, &[fill(f)]); }
    let warm = arena_allocs(&hal, sid);
    for f in first + 5..first + 15 { upload_frame(&hal, sid, f, size, &[fill(f)]); }
    check_tail(&hal, sid, 9, size, &fill(first + 14));
    assert_eq!(arena_allocs(&hal, sid), warm, "steady frames after the big one allocated upload arenas");
    assert!(hal.close(sid));
}

/// A texture upload larger than an arena spreads over the arenas the pool holds instead of
/// making one of its own size at its submit (a 32 MiB texture's took 5.3 ms of the frame), and
/// every row lands in its place.
#[test]
fn an_upload_larger_than_an_arena_uses_the_pools_arenas() {
    let (hal, info) = open();
    let sid = info.session;
    resources(&hal, sid);
    let size = [2048, 1536]; // 12 MiB: more than the largest arena a batch asks for
    let mut w = CmdWriter::new(sid);
    w.texture_create(UPLOAD, usage::SAMPLED, format::RGBA8, size[0], size[1], [1, 1], Attr::default());
    hal.submit(&w.buf());
    let (first, _) = rendered(&hal, sid, TEX, target::TEXTURE, [32, 32], 1);
    // frames of four 4 MiB uploads leave 4 MiB arenas in the pool
    let band = [size[0], 512];
    for f in first + 1..first + 4 { upload_frame(&hal, sid, f, band, &(0..4).map(|i| rows(band, f * 4 + i)).collect::<Vec<_>>()); }
    let warm = arena_allocs(&hal, sid);
    let big = rows(size, 7);
    upload_frame(&hal, sid, first + 4, size, std::slice::from_ref(&big));
    let allocs = arena_allocs(&hal, sid);
    // a 16 pixel wide column of every row (96 KiB: more than the 64 KiB event arena `until`
    // starts with)
    let mut w = CmdWriter::new(sid);
    w.texture_readback(UPLOAD, 10, [0, 0, 16, size[1]]);
    hal.submit(&w.buf());
    let got = pixels(&hal, sid, 10);
    assert_eq!(got.len(), size[1] as usize * 64, "the readback's size");
    let row = size[0] as usize * 4;
    let wrong = (0..size[1] as usize).find(|&y| got[y * 64..][..64] != big[y * row..][..64]);
    assert!(wrong.is_none(), "row {wrong:?} of the large upload is not where it belongs (it reads {:?}, wants {:?})",
        wrong.map(|y| got[y * 64]), wrong.map(|y| big[y * row]));
    assert_eq!(allocs, warm, "the large upload made an arena at its submit");
    assert!(hal.close(sid));
}

#[test]
fn a_child_frame_wakes_the_parent_at_its_completion_without_the_child_pumping() {
    // the WM pumps; the child presents an embedded window frame and then does not pump (it is
    // building its next frame): the completion itself must wake the WM with the ChildFrame
    let (hal, info) = open();
    let parent = info.session;
    let child = hal.open_domain(&OpenReq { backend: backend_id::VULKAN, app_key: 77, flags: open_flags::OFFSCREEN_WINDOWS, dpi_hint: 0.0, parent }, Caps::default()).session;
    assert_ne!(child, 0);
    let mut w = CmdWriter::new(child);
    w.window_create(WINDOW, window_kind::NORMAL, Id::NONE, [0.0, 0.0, 32.0, 32.0], false);
    hal.submit(&w.buf());
    until(&hal, parent, |e| matches!(e, HalEvent::ChildWindow { child: c, .. } if c == child));
    // the parent's queue is empty and its pump blocked before the child presents
    let waiter = {
        let hal = hal.clone();
        std::thread::spawn(move || {
            let mut store = EventStore::new(parent, 64, 65536);
            let deadline = Instant::now() + Duration::from_secs(5);
            while Instant::now() < deadline {
                let mut buf = store.buf();
                let n = hal.pump(5_000_000_000, &mut buf);
                if store.reader(n, buf.arena_len).any(|(_, e)| matches!(e, HalEvent::ChildFrame { frame: 1, .. })) {
                    return Some(Instant::now());
                }
            }
            None
        })
    };
    std::thread::sleep(Duration::from_millis(100));
    let turns_before = hal.pump_counts().into_iter().find(|(id, _)| *id == parent).map(|(_, c)| c.turns).unwrap_or(0);
    let mut w = CmdWriter::new(child);
    w.frame_begin(1, FrameMeta::default());
    w.pass(pass(Id::NONE, 32, 32, [0.0, 1.0, 0.0, 1.0]));
    w.frame_end(WINDOW, target::WINDOW);
    let sent = Instant::now();
    hal.submit(&w.buf());
    let got = waiter.join().unwrap().expect("the parent heard the child's frame while the child did not pump");
    let turns = hal.pump_counts().into_iter().find(|(id, _)| *id == parent).map(|(_, c)| c.turns).unwrap_or(0) - turns_before;
    eprintln!("child frame -> parent ChildFrame in {:?}, {turns} parent turns", got - sent);
    assert!(got - sent < Duration::from_secs(2), "{:?}", got - sent);
    assert!(hal.close(child));
    assert!(hal.close(parent));
}

#[test]
fn a_shared_program_compile_wakes_every_session_that_waits_for_it() {
    // Programs are shared by shader content: a second session that creates the same pipeline
    // while the first one's compile runs waits on that compile and must be woken by its answer,
    // not only the session that started it.
    let (hal, first) = open();
    let second = hal.open(&OpenReq { backend: backend_id::VULKAN, flags: open_flags::OFFSCREEN_WINDOWS, ..Default::default() });
    assert_ne!(second.session, 0);
    let blob = CmdWriter::pipeline_blob(PipelineDesc { outputs: 1, ..Default::default() }, &shader(),
        &[u32::MAX, u32::MAX, u32::MAX, u32::MAX, u32::MAX, 0], &[16]);
    for sid in [first.session, second.session] {
        let mut w = CmdWriter::new(sid);
        w.pipeline_create(PIPE, dialect::SPIRV, Attr::default(), &blob);
        hal.submit(&w.buf());
    }
    // one long pump: the answer must arrive by a wake, well before the pump's own timeout
    let start = Instant::now();
    let mut store = EventStore::new(second.session, 64, 65536);
    let mut ready = false;
    while !ready && start.elapsed() < Duration::from_secs(20) {
        let mut buf = store.buf();
        let n = hal.pump(20_000_000_000, &mut buf);
        for (_, event) in store.reader(n, buf.arena_len) {
            if matches!(event, HalEvent::PipelineReady { pipeline } if pipeline == PIPE) { ready = true; }
        }
    }
    assert!(ready, "the second session never heard its pipeline was ready");
    assert!(start.elapsed() < Duration::from_secs(10), "the second session was not woken by the shared compile ({:?})", start.elapsed());
    assert!(hal.close(second.session));
    assert!(hal.close(first.session));
}

#[test]
fn a_pipeline_on_an_already_compiled_shared_program_is_answered_without_another_submit() {
    // Session A compiles program P and hears it is ready; then an otherwise idle session B
    // creates a pipeline on the same P. B must hear PipelineReady from its own pump, with no
    // other session submitting anything.
    let (hal, first) = open();
    let second = hal.open(&OpenReq { backend: backend_id::VULKAN, flags: open_flags::OFFSCREEN_WINDOWS, ..Default::default() });
    assert_ne!(second.session, 0);
    let blob = CmdWriter::pipeline_blob(PipelineDesc { outputs: 1, ..Default::default() }, &shader(),
        &[u32::MAX, u32::MAX, u32::MAX, u32::MAX, u32::MAX, 0], &[16]);
    let ready = |sid: u32| {
        let start = Instant::now();
        let mut store = EventStore::new(sid, 64, 65536);
        while start.elapsed() < Duration::from_secs(20) {
            let mut buf = store.buf();
            let n = hal.pump(20_000_000_000, &mut buf);
            for (_, event) in store.reader(n, buf.arena_len) {
                if matches!(event, HalEvent::PipelineReady { pipeline } if pipeline == PIPE) { return Some(start.elapsed()); }
            }
        }
        None
    };
    resources(&hal, first.session);
    let mut w = CmdWriter::new(second.session);
    w.pipeline_create(PIPE, dialect::SPIRV, Attr::default(), &blob);
    hal.submit(&w.buf());
    let took = ready(second.session).expect("the second session never heard its pipeline was ready");
    assert!(took < Duration::from_secs(2), "the second session heard it only after {took:?}");
    if first.flags & info_flags::MULTIVIEW != 0 {
        // The shared shader has only mono stages. Its first stereo draw must
        // revoke a previously acknowledged layout in B, even with no Add blend.
        let colors = [format::RGBA8, u32::MAX, u32::MAX, u32::MAX];
        let wanted = |sid, layout, views| {
            let mut w = CmdWriter::new(sid);
            w.pipeline_wanted_in(PIPE, layout, Id::NONE, colors, u32::MAX, u16::from_le_bytes([1, views]));
            hal.submit(&w.buf());
        };
        wanted(second.session, 7, 2);
        until(&hal, second.session, |e| matches!(e, HalEvent::PipelineLayoutReady { pipeline: PIPE, layout: 7 }));
        let stereo = Id::new(2, 1);
        let mut w = CmdWriter::new(first.session);
        w.texture_create(stereo, usage::ARRAY | usage::RENDER_TARGET, format::RGBA8, 8, 8, [2, 1], Attr::default());
        w.frame_begin(1, FrameMeta::default());
        w.pass(Pass { views: 2, ..pass(stereo, 8, 8, [0.0; 4]) });
        w.draw(draw());
        w.frame_end(stereo, target::TEXTURE);
        hal.submit(&w.buf());
        let rejected = |e: HalEvent<'_>, want| matches!(e,
            HalEvent::PipelineLayoutFailed { pipeline: PIPE, layout, log }
                if layout == want && log == b"the shader has no multiview stages for a multiview pass");
        until(&hal, first.session, |e| rejected(e, makepad_hal::cmds::PipelineLayout::UNPROBED));
        until(&hal, second.session, |e| rejected(e, 7));
        wanted(first.session, 8, 2);
        until(&hal, first.session, |e| rejected(e, 8));
        wanted(first.session, 9, 1);
        until(&hal, first.session, |e| matches!(e, HalEvent::PipelineLayoutReady { pipeline: PIPE, layout: 9 }));
        rendered(&hal, first.session, TEX, target::TEXTURE, [32, 32], 2);
    }
    assert!(hal.close(second.session));
    assert!(hal.close(first.session));
}

/// A pass a pixel larger than its colour target (a target floored where its pass was ceiled, at
/// a fractional scale such as 1.41) still draws: clipped to the target, never refused. Refused,
/// the pass drew nothing every frame (Scope's Glass look and History view on a node).
#[test]
fn a_pass_a_pixel_larger_than_its_target_still_draws() {
    let (hal, info) = open();
    let sid = info.session;
    resources(&hal, sid);
    let deadline = Instant::now() + Duration::from_secs(30);
    let mut frame = 1;
    loop {
        assert!(Instant::now() < deadline, "the oversized pass never drew");
        let before = hal.with_world(|w| w.session(sid).unwrap().stats);
        let mut w = CmdWriter::new(sid);
        w.frame_begin(frame, FrameMeta::default());
        let mut p = pass(TEX, 33, 33, [17.0 / 255.0, 34.0 / 255.0, 51.0 / 255.0, 1.0]);
        p.dpi = 1.41;
        w.pass(p);
        w.draw(draw());
        w.frame_end(TEX, target::TEXTURE);
        hal.submit(&w.buf());
        frame_done(&hal, sid, frame);
        let after = hal.with_world(|w| w.session(sid).unwrap().stats);
        assert_eq!(after.passes - before.passes, 1, "the pass was refused");
        assert_eq!(after.clamped_passes - before.clamped_passes, 1);
        if before.skipped_draws == after.skipped_draws { break; }
        frame += 1;
    }
    let mut w = CmdWriter::new(sid);
    w.texture_readback(TEX, 3, [0, 0, 32, 32]); hal.submit(&w.buf());
    let image = pixels(&hal, sid, 3);
    // the clear in the top corners, the triangle's base along the bottom
    for x in [0, 31] { assert_eq!(&image[x * 4..][..4], &[17, 34, 51, 255]); }
    for x in [6, 16, 26] { assert_eq!(&image[(29 * 32 + x) * 4..][..4], &[255; 4], "x {x}"); }
    assert!(hal.close(sid));
}

/// A pass into a texture of its own keeps its viewport's size in a window's frame: a blur at
/// half the window's size (the run loader's veil) was sized as the window and drawn clipped to
/// its half-size target.
#[test]
fn a_texture_pass_in_a_window_frame_keeps_its_own_size() {
    let (hal, info) = open();
    let sid = info.session;
    resources(&hal, sid);
    let half = Id::new(110, 1);
    let mut w = CmdWriter::new(sid);
    w.window_create(WINDOW, window_kind::NORMAL, Id::NONE, [0.0, 0.0, 32.0, 32.0], false);
    w.texture_create(half, usage::RENDER_TARGET | usage::SAMPLED, format::RGBA8, 16, 16, [1, 1], Attr::default());
    hal.submit(&w.buf());
    let stats = |hal: &Hal| hal.with_world(|w| w.session(sid).unwrap().stats);
    let before = stats(&hal);
    let mut w = CmdWriter::new(sid);
    w.frame_begin(1, FrameMeta::default());
    w.pass(pass(half, 16, 16, [0.0; 4]));
    w.draw(draw());
    w.pass(pass(Id::NONE, 32, 32, [0.0, 0.0, 0.0, 1.0]));
    w.draw(draw());
    w.frame_end(WINDOW, target::WINDOW);
    hal.submit(&w.buf());
    frame_done(&hal, sid, 1);
    let after = stats(&hal);
    assert_eq!(after.bad_args, 0);
    assert_eq!(after.passes - before.passes, 2, "both passes ran");
    assert_eq!(after.clamped_passes, before.clamped_passes, "the half-size pass was sized as the window");
    assert!(hal.close(sid));
}

/// A retained buffer reads as zeros wherever the app has not written: never written, written in
/// part, filled in order by its first updates (those are not zeroed first: it would write the
/// bytes twice), or written in order only up to a point. The reads are in the batch that made
/// the buffers, so the zeroing the backend defers to the submission is in place before the GPU
/// copies them. The memory of a destroyed buffer full of 0xee goes back first, for the driver to
/// hand out again.
#[test]
fn a_retained_buffer_reads_zero_where_it_was_not_written() {
    let (hal, info) = open();
    let sid = info.session;
    let (old, never, part, whole, prefix) = (Id::new(4, 1), Id::new(5, 1), Id::new(6, 1), Id::new(7, 1), Id::new(8, 1));
    let mut w = CmdWriter::new(sid);
    w.buffer_create(old, buffer_kind::INSTANCE, 4096, Attr::default());
    w.buffer_update(old, 0, &[0xee; 4096]);
    w.buffer_destroy(old);
    hal.submit(&w.buf());
    let mut w = CmdWriter::new(sid);
    for id in [never, part, whole, prefix] { w.buffer_create(id, buffer_kind::INSTANCE, 4096, Attr::default()); }
    w.buffer_update(part, 64, &[0xab; 32]);
    w.buffer_update(whole, 0, &[0xcd; 1024]);
    w.buffer_update(whole, 1024, &[0xcd; 3072]);
    w.buffer_update(whole, 16, &[0x01; 16]);
    w.buffer_update(prefix, 0, &[0x77; 1000]);
    w.buffer_update(prefix, 1000, &[0x78; 24]);
    for (req, id) in [(1, never), (2, part), (3, whole), (4, prefix)] { w.read_buffers(req, &[BufferReadRange { id: id, offset: 0, len: 4096 }]); }
    hal.submit(&w.buf());
    let mut got: [Vec<u8>; 4] = Default::default();
    until(&hal, sid, |e| {
        if let HalEvent::BufferLeases { req: req @ 1..=4, status, records } = e {
            assert_eq!(status, readback::OK);
            use makepad_hal::buffers::Wire;
            let record = makepad_hal::lease::Record::read(records);
            got[req as usize - 1] = unsafe { std::slice::from_raw_parts(record.ptr as *const u8, record.len as usize) }.to_vec();
            hal_lease_release(record.token);
        }
        got.iter().all(|g| !g.is_empty())
    });
    assert!(got[0].iter().all(|&b| b == 0), "a buffer never written reads zero");
    let want_part: Vec<u8> = (0..4096).map(|i| if (64..96).contains(&i) { 0xab } else { 0 }).collect();
    assert!(got[1] == want_part, "a buffer written in part reads zero around the write");
    let want_whole: Vec<u8> = (0..4096).map(|i| if (16..32).contains(&i) { 0x01 } else { 0xcd }).collect();
    assert!(got[2] == want_whole, "a buffer written whole reads its writes");
    let want_prefix: Vec<u8> = (0..4096).map(|i| if i < 1000 { 0x77 } else if i < 1024 { 0x78 } else { 0 }).collect();
    assert!(got[3] == want_prefix, "a buffer written in order up to a point reads zero after it");
    assert_eq!(hal.with_world(|w| w.session(sid).unwrap().stats.bad_args), 0);
    assert!(hal.close(sid));
}

/// The draws of a pass that name an occlusion query count their samples into it, however the
/// queries are ordered; a query no draw names keeps what its buffer held.
#[test]
fn occlusion_queries_count_the_samples_of_their_draws() {
    let (hal, info) = open();
    let sid = info.session;
    resources(&hal, sid);
    let set = Id::new(4, 1);
    let deadline = Instant::now() + Duration::from_secs(30);
    let mut frame = 1;
    loop {
        assert!(Instant::now() < deadline, "pipeline variant did not become drawable");
        let before = hal.with_world(|w| w.session(sid).unwrap().stats);
        let mut w = CmdWriter::new(sid);
        if frame == 1 { w.buffer_create(set, buffer_kind::STORAGE, 32, Attr::default()); }
        w.buffer_update(set, 0, &[0xee; 32]);
        w.frame_begin(frame, FrameMeta::default());
        w.pass(pass(TEX, 32, 32, [0.0; 4]));
        let mut count = |query: Option<u32>, scissor: [f32; 4]| {
            let flags = if query.is_some() { draw_ext_flags::HAS_OCCLUSION_QUERY } else { 0 };
            w.draw_ext(Draw { scissor, ..draw() }, DrawExt { flags, occlusion_set: set, occlusion_query: query.unwrap_or(0), ..Default::default() });
        };
        count(Some(3), [14.0, 24.0, 4.0, 4.0]); // two draws inside the triangle
        count(Some(3), [14.0, 24.0, 4.0, 4.0]);
        count(None, [f32::NAN; 4]);
        count(Some(0), [0.0, 0.0, 2.0, 2.0]); // a corner the triangle leaves clear
        count(Some(1), [14.0, 24.0, 4.0, 4.0]);
        w.frame_end(TEX, target::TEXTURE);
        hal.submit(&w.buf());
        frame_done(&hal, sid, frame);
        let after = hal.with_world(|w| w.session(sid).unwrap().stats);
        assert_eq!(after.bad_args, 0);
        if before.skipped_draws == after.skipped_draws { break; }
        frame += 1;
    }
    let mut w = CmdWriter::new(sid);
    w.read_buffers(1, &[BufferReadRange { id: set, offset: 0, len: 32 }]);
    hal.submit(&w.buf());
    let mut counts = Vec::new();
    until(&hal, sid, |e| {
        let HalEvent::BufferLeases { req: 1, status, records } = e else { return false };
        assert_eq!(status, readback::OK);
        use makepad_hal::buffers::Wire;
        let record = makepad_hal::lease::Record::read(records);
        // SAFETY: the lease keeps its bytes until the release below.
        let bytes = unsafe { std::slice::from_raw_parts(record.ptr as *const u8, record.len as usize) };
        counts.extend(bytes.chunks_exact(8).map(|b| u64::from_le_bytes(b.try_into().unwrap())));
        hal_lease_release(record.token);
        true
    });
    // (a device without precise queries may count any number of the samples that pass)
    assert!(matches!(counts[..], [0, 1..=16, 0xeeee_eeee_eeee_eeee, 1..=32]), "{counts:?}");
    assert!(hal.close(sid));
}

/// An upload from a temporary (`&vec![..]`: freed at the end of its statement, its block handed
/// out again before the submit) lands the bytes of the call: the writer copied them at the call.
#[test]
fn uploads_from_freed_temporaries_land_the_bytes_of_the_call() {
    let (hal, info) = open();
    let sid = info.session;
    let (buffer, slab, texture) = (Id::new(9, 1), Id::new(10, 1), Id::new(9, 1));
    let want_buffer: Vec<u8> = (0..4096u32).map(|i| (i * 7 + 3) as u8).collect();
    let want_texels: Vec<u8> = (0..16 * 16 * 4u32).map(|i| (i * 13 + 5) as u8).collect();
    let mut w = CmdWriter::new(sid);
    w.buffer_create(buffer, buffer_kind::INSTANCE, 4096, Attr::default());
    w.buffer_create(slab, buffer_kind::INSTANCE | buffer_kind::APPEND, 4096, Attr::default());
    w.texture_create(texture, usage::SAMPLED | usage::RENDER_TARGET, format::RGBA8, 16, 16, [1, 1], Attr::default());
    w.buffer_update(buffer, 0, &want_buffer.clone());
    w.buffer_update_parts(slab, &[(0, &want_buffer[..1000]), (1000, &want_buffer[1000..2048]), (2048, &want_buffer[2048..])]);
    w.texture_update(texture, 0, [0, 0, 16, 16], 0, &want_texels.clone());
    let scribble = [vec![0xeeu8; 4096], vec![0xee; 1024]];
    w.read_buffers(1, &[buffer, slab].map(|id| BufferReadRange { id, offset: 0, len: 4096 }));
    w.texture_readback(texture, 2, [0, 0, 16, 16]);
    hal.submit(&w.buf());
    drop(scribble);
    let mut got: [Vec<u8>; 3] = Default::default();
    until(&hal, sid, |e| {
        if let HalEvent::BufferLeases { req: 1, status, records } = e {
            use makepad_hal::{buffers::Wire, lease::{Held, Record}};
            assert_eq!(status, readback::OK);
            assert_eq!(records.len(), 2 * Record::SIZE, "one lease for each buffer");
            for (out, record) in got[..2].iter_mut().zip(records.chunks_exact(Record::SIZE)) {
                // SAFETY: this process pumped the event and takes each lease once.
                *out = unsafe { Held::from_payload(record) }.unwrap().to_vec();
            }
        }
        if let HalEvent::Readback { req: 2, status, lease, .. } = e {
            // SAFETY: this process pumped the event and takes its lease once.
            let pixels = unsafe { makepad_hal::lease::Held::from_payload(lease) }.unwrap();
            assert_eq!(status, readback::OK);
            got[2] = pixels.to_vec();
        }
        got.iter().all(|g| !g.is_empty())
    });
    assert!(got[0] == want_buffer, "the buffer holds other bytes than its upload's");
    assert!(got[1] == want_buffer, "the APPEND slab holds all three parts in order");
    assert!(got[2] == want_texels, "the texture holds other bytes than its upload's");
    assert_eq!(hal.with_world(|w| w.session(sid).unwrap().stats.bad_args), 0);
    assert!(hal.close(sid));
}

#[test]
fn uniform_stream_renders_pass_list_draw_and_short_block() {
    const MONO: Id = Id::new(5, 1);
    const STEREO: Id = Id::new(6, 1);
    const QUAD: Id = Id::new(5, 1);
    const INDICES: Id = Id::new(6, 1);
    const PIPELINE: Id = Id::new(5, 1);
    let (hal, info) = open();
    let sid = info.session;
    let mut w = CmdWriter::new(sid);
    w.set_uniform_align(info.effective_uniform_align());
    for target in [MONO, STEREO] {
        w.texture_create(target, usage::RENDER_TARGET | usage::SAMPLED, format::RGBA8, 16, 8, [1, 1], Attr::default());
    }
    // Extend past the left edge so each stereo view must clip to its own rectangle.
    let quad: Vec<u8> = [-3.0f32, -1.0, 0.0, 1.0, 1.0, -1.0, 0.0, 1.0,
        1.0, 1.0, 0.0, 1.0, -3.0, 1.0, 0.0, 1.0].into_iter().flat_map(f32::to_le_bytes).collect();
    let indices: Vec<u8> = [0u16, 1, 2, 0, 2, 3].into_iter().flat_map(u16::to_le_bytes).collect();
    w.buffer_create(QUAD, buffer_kind::VERTEX, quad.len() as u64, Attr::default());
    w.buffer_update(QUAD, 0, &quad);
    w.buffer_create(INDICES, buffer_kind::INDEX, indices.len() as u64, Attr::default());
    w.buffer_update(INDICES, 0, &indices);
    let source = uniform_color_shader(3);
    let none = pipeline_binding::NONE;
    let desc = PipelineDesc { outputs: 1, color_formats: [format::RGBA8, 0, 0, 0], ..Default::default() };
    let blob = CmdWriter::pipeline_blob(desc, &source, &[0, 1, 2, none, none, 0], &[16]);
    w.pipeline_create(PIPELINE, dialect::SPIRV, Attr::default(), &blob);
    hal.submit(&w.buf());
    until(&hal, sid, |e| matches!(e, HalEvent::PipelineReady { pipeline } if pipeline == PIPELINE));
    let finish = |w: &mut CmdWriter, frame: u64, target: Id, expected: &[(Id, [u8; 4], [u8; 4])]| {
        w.frame_end(target, target::TEXTURE);
        hal.submit(&w.buf());
        frame_done(&hal, sid, frame);
        for &(target, left, right) in expected {
            w.clear();
            w.texture_readback(target, frame as u32, [0, 0, 16, 8]);
            hal.submit(&w.buf());
            let image = pixels(&hal, sid, frame as u32);
            assert_eq!(image.len(), 16 * 8 * 4);
            for (k, pixel) in image.chunks_exact(4).enumerate() {
                let want = if k % 16 < 8 { left } else { right };
                assert!(pixel.iter().zip(want).all(|(&a, b)| a.abs_diff(b) <= 1),
                    "frame {frame}, target {target:?}, pixel ({}, {}) was {pixel:?}, expected {want:?}", k % 16, k / 16);
            }
        }
    };
    w.clear();
    w.frame_begin(1, FrameMeta::default());
    let pass = Pass { viewport: [0.0, 0.0, 16.0, 8.0], dpi: 1.0, load: [pass_load::CLEAR; 5], ..Default::default() };
    let mono = Pass { color: [MONO, Id::NONE, Id::NONE, Id::NONE], ..pass };
    let stereo = Pass { color: [STEREO, Id::NONE, Id::NONE, Id::NONE], ..pass };
    let uniforms = w.put_uniform(&[0.0f32, 0.0, 0.0, 1.0]);
    w.pass(Pass { uniforms, ..mono });
    let list = w.put_uniform(&[0.0f32, 0.5]);
    let draw = Draw { pipeline: PIPELINE, vb: QUAD, ib: INDICES, index: [0, 6], inst: Inst::none(1),
        scissor: [f32::NAN; 4], ..Default::default() };
    for (x, red) in [(0.0, 0.25f32), (8.0, 0.75)] {
        let call = w.put_uniform(&[red, 0.0, 0.0, 0.0]);
        w.draw(Draw { scissor: [x, 0.0, 8.0, 8.0], uniforms: [call, list, Range::default(), Range::default()], ..draw });
    }

    let left = [0.0, 0.0, 0.0, 1.0].map(f32::to_ne_bytes);
    let right = [0.0, 0.0, 1.0, 1.0].map(f32::to_ne_bytes);
    let (uniforms, uniform_stride) = w.put_pass_views_uniforms(&[left.as_flattened(), right.as_flattened()]);
    let view_rects = w.put_rects(&[[0.0, 0.0, 8.0, 8.0], [8.0, 0.0, 8.0, 8.0]]);
    w.pass(Pass { uniforms, uniform_stride, view_rects, ..stereo });
    let call = w.put_uniform(&[0.25f32, 0.0, 0.0, 0.0]);
    w.draw(Draw { uniforms: [call, list, Range::default(), Range::default()], ..draw });
    finish(&mut w, 1, STEREO, &[
        (MONO, [64, 128, 0, 255], [191, 128, 0, 255]),
        (STEREO, [64, 128, 0, 255], [64, 128, 255, 255]),
    ]);
    let stats = || hal.with_world(|wd| wd.session(sid).unwrap().stats);
    let first = stats();
    assert_eq!((first.draws, first.skipped_draws, first.bad_args), (3, 0, 0));

    w.clear();
    w.frame_begin(2, FrameMeta::default());
    let uniforms = w.put_uniform(&[0.0f32, 0.0, 0.5, 1.0]);
    w.pass(Pass { uniforms, ..mono });
    let list = w.put_uniform(&[0.0f32, 0.5]);
    let call = w.put_uniform(&[0.75f32, 0.0, 0.0, 0.0]);
    let left_draw = Draw { scissor: [0.0, 0.0, 8.0, 8.0], ..draw };
    let right_draw = Draw { scissor: [8.0, 0.0, 8.0, 8.0], ..draw };
    let empty = Range::default();
    w.draw(Draw { uniforms: [call, list, empty, empty], ..left_draw });
    w.draw(Draw { uniforms: [empty; 4], ..right_draw });
    w.pass(stereo);
    let call = w.put_uniform(&[0.25f32, 0.0, 0.0, 0.0]);
    w.draw(Draw { uniforms: [call, empty, empty, empty], ..draw });
    finish(&mut w, 2, STEREO, &[
        (MONO, [191, 128, 128, 255], [0, 0, 128, 255]),
        (STEREO, [64, 0, 0, 0], [64, 0, 0, 0]),
    ]);
    let before = stats();
    assert_eq!((before.bad_args, before.skipped_draws), (0, 0));

    w.clear();
    w.frame_begin(3, FrameMeta::default());
    let uniforms = w.put_uniform(&[0.0f32, 0.0, 0.0, 1.0]);
    w.pass(Pass { uniforms, ..mono });
    let list = w.put_uniform(&[0.0f32, 0.5]);
    let call = w.put_uniform(&[0.5f32, 0.0, 0.0, 0.0]);
    w.draw(Draw { uniforms: [call, list, empty, empty], ..left_draw });
    for off in [4, 16 * w.uniform_align()] {
        w.draw(Draw { uniforms: [Range { off, len: 16 }, list, empty, empty], ..right_draw });
    }
    finish(&mut w, 3, MONO, &[(MONO, [128, 128, 0, 255], [0, 0, 0, 0])]);
    let after = stats();
    assert_eq!(after.bad_args - before.bad_args, 2, "rejected uniform arguments");
    assert_eq!(after.skipped_draws - before.skipped_draws, 2, "skipped invalid draws");
    assert!(hal.close(sid));
}

/// HDR addition includes alpha; a raw pipeline and a non-blending draw still replace texels.
#[test]
fn rgba16f_add_and_raw_writes() {
    let (hal, info) = open();
    let sid = info.session;
    const TARGET: Id = Id::new(30, 1);
    const VERTICES: Id = Id::new(30, 1);
    const INDICES: Id = Id::new(31, 1);
    const ADD: Id = Id::new(30, 1);
    const RAW: Id = Id::new(31, 1);
    let mut w = CmdWriter::new(sid);
    w.texture_create(TARGET, usage::RENDER_TARGET | usage::SAMPLED, format::RGBA16F, 2, 2, [1, 1], Attr::default());
    let vertices: Vec<u8> = [-1.0f32, -1.0, 0.0, 1.0, 1.0, -1.0, 0.0, 1.0, 1.0, 1.0, 0.0, 1.0, -1.0, 1.0, 0.0, 1.0].into_iter().flat_map(f32::to_le_bytes).collect();
    let indices: Vec<u8> = [0u16, 1, 2, 0, 2, 3].into_iter().flat_map(u16::to_le_bytes).collect();
    w.buffer_create(VERTICES, buffer_kind::VERTEX, vertices.len() as u64, Attr::default());
    w.buffer_update(VERTICES, 0, &vertices);
    w.buffer_create(INDICES, buffer_kind::INDEX, indices.len() as u64, Attr::default());
    w.buffer_update(INDICES, 0, &indices);
    let source = uniform_color_shader(1);
    let none = pipeline_binding::NONE;
    for (id, blend) in [(ADD, pipeline_blend::ADD), (RAW, pipeline_blend::RAW)] {
        let blob = CmdWriter::pipeline_blob(PipelineDesc { outputs: 1, color_formats: [format::RGBA16F, 0, 0, 0], blend, instance_stride: 0, ..Default::default() },
            &source, &[none, 0, none, none, none, 0], &[16]);
        w.pipeline_create(id, dialect::SPIRV, Attr::default(), &blob);
    }
    hal.submit(&w.buf());
    let mut ready = [false; 2];
    until(&hal, sid, |e| {
        if let HalEvent::PipelineReady { pipeline } = e {
            if pipeline == ADD { ready[0] = true; }
            if pipeline == RAW { ready[1] = true; }
        }
        ready.iter().all(|v| *v)
    });
    // Half encodings of (3.75, 0.75, 4.125, 2.0) and (2.25, 0.5, 0.125, 1.0).
    let sum = [0x4380u16, 0x3a00, 0x4420, 0x4000];
    let second = [0x4080u16, 0x3800, 0x3000, 0x3c00];
    for (case, (pipeline, flags, want)) in [(ADD, Draw::BLEND, sum), (RAW, Draw::BLEND, second), (ADD, 0, second)].into_iter().enumerate() {
        let frame = case as u64 + 1;
        w.clear();
        w.frame_begin(frame, FrameMeta::default());
        for (i, color) in [[1.5f32, 0.25, 4.0, 1.0], [2.25, 0.5, 0.125, 1.0]].iter().enumerate() {
            let mut pass = pass(TARGET, 2, 2, [0.0; 4]);
            if i != 0 { pass.load[0] = pass_load::LOAD; }
            pass.uniforms = w.put_uniform(color);
            w.pass(pass);
            let inst = Inst::none(1);
            w.draw(Draw { pipeline, vb: VERTICES, ib: INDICES, index: [0, 6], inst, flags,
                scissor: [f32::NAN; 4], bounds: [f32::NAN; 4], ..Default::default() });
        }
        w.frame_end(TARGET, target::TEXTURE);
        hal.submit(&w.buf());
        frame_done(&hal, sid, frame);
        w.clear();
        w.texture_readback(TARGET, frame as u32, [0, 0, 2, 2]);
        hal.submit(&w.buf());
        until(&hal, sid, |e| {
            let HalEvent::Readback { req, status, lease, .. } = e else { return false };
            if req != frame as u32 { return false; }
            // SAFETY: this process pumped the event and takes its lease once.
            let pixels = unsafe { makepad_hal::lease::Held::from_payload(lease) }.unwrap();
            assert_eq!(status, readback::NATIVE, "float readback preserves HDR values");
            assert_eq!(pixels.len(), 2 * 2 * 8);
            for (channel, bytes) in pixels.chunks_exact(2).enumerate() {
                let got = u16::from_le_bytes([bytes[0], bytes[1]]);
                assert!(got.abs_diff(want[channel % 4]) <= 1, "case {case}, channel {channel}: half {got:#06x}, expected {:#06x} within one half ULP", want[channel % 4]);
            }
            true
        });
    }
    let stats = hal.with_world(|world| world.session(sid).unwrap().stats);
    assert_eq!(stats.bad_args, 0);
    assert_eq!(stats.skipped_draws, 0, "all six quads were drawn");
    assert!(hal.close(sid));
}
