//! Host integration tests for `os/relax_host/src/hal_intel.rs`, driving the real
//! `IntelBackend` on `makepad_os_intel::mock_hw::MockIntelHw` with compiled `MKPINT1` `DrawQuad`
//! shaders, `CmdWriter` `FramePacket`s, double-buffered Intel Display `PLANE_SURF` flips,
//! and pointer input.
//!
//! Run with:
//! `RUSTFLAGS="--cfg makepad_os -D warnings" cargo test --manifest-path os/platforms/x86_64/intel_isa/Cargo.toml --test hal_intel`
#![cfg(makepad_os)]

#[allow(dead_code)]
#[path = "../../../../relax_host/src/hal_intel.rs"]
mod hal_intel;
#[path = "../../../../relax_host/src/hal_pci_window.rs"]
mod hal_pci_window;

use std::collections::VecDeque;
use std::sync::{Arc, Mutex};

use hal_intel::{arch_for_gen, FbTarget, InputPoller, IntelBackend};
use makepad_hal::buffers::{CmdWriter, EventStore};
use makepad_hal::events::HalEvent;
use makepad_hal::types::*;
use makepad_hal::{Backend, BackendCtx, Hal};
use makepad_os_core::abi::{VirtioInputEvent, EV_ABS, EV_KEY, EV_SYN};
use makepad_os_core::drv::Mmio;
use makepad_os_intel::dev::IntelDevice;
use makepad_os_intel::eng3d::ColorTargetFormat;
use makepad_os_intel::gtt::PAGE_SIZE;
use makepad_os_intel::mock_hw::{FakeClock, MockGpuAlloc, MockIntelGgtt, MockIntelHw};
use makepad_os_intel::pci::IntelGpuGen;
use makepad_os_intel::{GpuAlloc, GpuBuf};
use makepad_os_intel_isa::binary::IntelDrawBinary;
use makepad_os_intel_isa::isa::IntelArch;
use makepad_script::shader_backend::ShaderBackend;
use makepad_script::shader_ir_draw::{compile_draw_shader_ir_with, IrCompileOptions};
use makepad_script::{ScriptMod, ScriptVm, ScriptVmBase, ScriptVmHost};

thread_local!(static ALLOCATIONS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) });

struct Counting;

// SAFETY: every call goes to the system allocator unchanged.
unsafe impl std::alloc::GlobalAlloc for Counting {
    unsafe fn alloc(&self, layout: std::alloc::Layout) -> *mut u8 {
        ALLOCATIONS.set(ALLOCATIONS.get() + 1);
        std::alloc::System.alloc(layout)
    }
    unsafe fn dealloc(&self, ptr: *mut u8, layout: std::alloc::Layout) {
        std::alloc::System.dealloc(ptr, layout)
    }
}

#[global_allocator]
static ALLOCATOR: Counting = Counting;

/// Single-threaded host test adapter making `Rc`-backed mock hardware `Send` for `Backend`.
struct TestSend<T>(T);
// SAFETY: Each integration test constructs a local `Hal` and drives it strictly on its own test thread.
unsafe impl<T> Send for TestSend<T> {}

impl Mmio for TestSend<MockIntelHw> {
    fn r8(&self, off: u32) -> u8 {
        self.0.r8(off)
    }
    fn r16(&self, off: u32) -> u16 {
        self.0.r16(off)
    }
    fn r32(&self, off: u32) -> u32 {
        self.0.r32(off)
    }
    fn w8(&self, off: u32, v: u8) {
        self.0.w8(off, v)
    }
    fn w16(&self, off: u32, v: u16) {
        self.0.w16(off, v)
    }
    fn w32(&self, off: u32, v: u32) {
        self.0.w32(off, v)
    }
    fn w64(&self, off: u32, v: u64) {
        self.0.w64(off, v)
    }
}

impl Mmio for TestSend<MockIntelGgtt> {
    fn r8(&self, off: u32) -> u8 {
        self.0.r8(off)
    }
    fn r16(&self, off: u32) -> u16 {
        self.0.r16(off)
    }
    fn r32(&self, off: u32) -> u32 {
        self.0.r32(off)
    }
    fn r64(&self, off: u32) -> u64 {
        self.0.r64(off)
    }
    fn w8(&self, off: u32, v: u8) {
        self.0.w8(off, v)
    }
    fn w16(&self, off: u32, v: u16) {
        self.0.w16(off, v)
    }
    fn w32(&self, off: u32, v: u32) {
        self.0.w32(off, v)
    }
    fn w64(&self, off: u32, v: u64) {
        self.0.w64(off, v)
    }
}

impl GpuAlloc for TestSend<MockGpuAlloc> {
    fn alloc_gpu(&mut self, size: usize, align: usize) -> Option<GpuBuf> {
        self.0.alloc_gpu(size, align)
    }
    fn free_gpu(&mut self, buf: GpuBuf) {
        self.0.free_gpu(buf)
    }
    fn read_buf(&self, buf: &GpuBuf, offset: usize, dst: &mut [u8]) {
        self.0.read_buf(buf, offset, dst)
    }
    fn write_buf(&mut self, buf: &GpuBuf, offset: usize, src: &[u8]) {
        self.0.write_buf(buf, offset, src)
    }
    fn lmem_size(&self) -> u64 {
        self.0.lmem_size()
    }
    fn read_lmem(&self, offset: u64, dst: &mut [u8]) -> bool {
        self.0.read_lmem(offset, dst)
    }
    fn write_lmem(&mut self, offset: u64, src: &[u8]) -> bool {
        self.0.write_lmem(offset, src)
    }
}

impl makepad_os_core::drv::Clock for TestSend<FakeClock> {
    fn now_ns(&self) -> u64 {
        self.0.now_ns()
    }
    fn wait(&self, ns: u64) {
        self.0.wait(ns)
    }
}

struct QueueInput(Arc<Mutex<VecDeque<VirtioInputEvent>>>);

impl InputPoller for QueueInput {
    fn poll_events(&mut self, out: &mut [VirtioInputEvent]) -> usize {
        let mut q = self.0.lock().unwrap();
        let mut n = 0;
        while n < out.len() {
            let Some(ev) = q.pop_front() else { break };
            out[n] = ev;
            n += 1;
        }
        n
    }
}

const TEST_DRAW_QUAD: &str = r#"
use mod.pod.*
use mod.math.*
use mod.shader
let DrawPassUniforms = struct{
    camera_projection: mat4x4f,
    camera_view: mat4x4f,
    dpi_factor: f32,
    time: f32,
    pad0: f32,
    pad1: f32
}
let QuadVertex = struct{ pos: vec2f }
{
    vertex_pos: shader.vertex_position(vec4f)
    fb0: shader.fragment_output(0, vec4f)
    draw_pass: shader.uniform_buffer(DrawPassUniforms)
    geom: shader.vertex_buffer(QuadVertex, nil)
    rect_pos: shader.instance(vec2f)
    rect_size: shader.instance(vec2f)
    color: shader.instance(vec4f)
    uv: shader.varying(vec2f)
    vertex: fn() {
        self.uv = self.geom.pos
        let p = self.geom.pos * self.rect_size + self.rect_pos
        self.vertex_pos = self.draw_pass.camera_projection * (self.draw_pass.camera_view * vec4f(p.x, p.y, 0.0, 1.0))
    }
    fragment: fn() {
        self.fb0 = vec4f(self.color.xyz * self.color.w, self.color.w)
    }
}
"#;

fn compile_intel_quad(arch: IntelArch) -> Vec<u8> {
    let mut host = ScriptVmHost::new(0i32, ());
    let mut vm = ScriptVm { host: host.host_context(), bx: Box::new(ScriptVmBase::new()) };
    vm.capture_errors();
    let value = vm.eval(ScriptMod::new("", "", "test_intel_quad.splash", 0, 0, TEST_DRAW_QUAD, &[]));
    let errors = vm.take_errors();
    assert!(errors.is_empty(), "splash eval errors: {errors:?}");
    let obj = value.as_object().expect("draw quad object");
    let output = compile_draw_shader_ir_with(
        &mut vm,
        obj,
        &IrCompileOptions::new(ShaderBackend::Metal, false, false, false, false),
    );
    assert!(!output.has_errors, "shader compile errors: {:?}", output.errors);
    let mut ir = output.ir.clone();
    let raw = IntelDrawBinary::compile_dialect_for_arch(arch, &output, &mut ir, &vm)
        .expect("MKPINT1 compile");
    let bin = IntelDrawBinary::decode(&raw).expect("MKPINT1 decode");
    assert_eq!(bin.arch, arch);
    assert_eq!((bin.geometry_words, bin.instance_words), (2, 8));
    raw
}

fn identity_mat4() -> [f32; 16] {
    [
        1.0, 0.0, 0.0, 0.0,
        0.0, 1.0, 0.0, 0.0,
        0.0, 0.0, 1.0, 0.0,
        0.0, 0.0, 0.0, 1.0,
    ]
}

fn f32_bytes(vals: &[f32]) -> Vec<u8> {
    vals.iter().flat_map(|v| v.to_le_bytes()).collect()
}

fn u16_bytes(vals: &[u16]) -> Vec<u8> {
    vals.iter().flat_map(|v| v.to_le_bytes()).collect()
}

#[test]
fn intel_backend_submits_draw_quad_flips_display_and_delivers_frame_done_and_pixels() {
    let mkpint = compile_intel_quad(IntelArch::Xe2);
    let (w, h) = (128u32, 64u32);
    let stride = w * 4;

    let (hw, ggtt, alloc, dev_id, ggtt_bytes) =
        MockIntelHw::new(IntelGpuGen::Xe2Hpg, 16 * 1024 * 1024, w, h);
    let hw_probe = hw.clone();
    let input_q = Arc::new(Mutex::new(VecDeque::new()));
    let input_q_backend = input_q.clone();

    let hal = Hal::new();
    let setup = Mutex::new(Some((
        TestSend(hw),
        TestSend(ggtt),
        TestSend(alloc),
        dev_id,
        ggtt_bytes,
    )));
    hal.register_backend(
        backend_id::INTEL,
        Box::new(move |_ctx: &BackendCtx| {
            let (hw, ggtt, alloc, dev_id, ggtt_bytes) =
                setup.lock().unwrap().take().ok_or("already opened")?;
            let clock = TestSend(FakeClock::default());
            let mut dev = IntelDevice::init(hw, ggtt, ggtt_bytes, &clock, alloc, dev_id)
                .map_err(|e| format!("{e:?}"))?;
            let fb_a = dev.alloc.alloc_gpu((stride * h) as usize, PAGE_SIZE).ok_or("fb_a OOM")?;
            let fb_b = dev.alloc.alloc_gpu((stride * h) as usize, PAGE_SIZE).ok_or("fb_b OOM")?;
            let front = FbTarget {
                buf: fb_a,
                ggtt_offset: None,
                width: w,
                height: h,
                stride_bytes: stride,
                format: ColorTargetFormat::Bgra8888Linear,
                owned: true,
            };
            let back = FbTarget { buf: fb_b, ..front };
            let backend = IntelBackend::from_device_double_buffered(
                dev,
                clock,
                QueueInput(input_q_backend.clone()),
                front,
                back,
                true,
            )?;
            Ok(Box::new(backend) as Box<dyn Backend>)
        }),
    );

    // Open with backend_id::AUTO on makepad_os -> must select registered INTEL backend.
    let info = hal.open(&OpenReq {
        backend: backend_id::AUTO,
        app_key: 0x8086_1111,
        flags: 0,
        dpi_hint: 1.0,
        parent: 0,
    });
    assert_ne!(info.session, 0);
    assert_eq!(info.backend, backend_id::INTEL);
    assert_eq!(info.dialect, dialect::INTEL_XE);
    assert_eq!(info.vendor_id, 0x8086);
    assert_eq!(info.max_window, [w, h]);
    assert_ne!(info.flags & info_flags::DIRECT_DISPLAY, 0);
    assert_ne!(info.flags & info_flags::DISPLAY_CLOCK, 0);

    let sid = info.session;
    let win = Id::new(0, 1);
    let vb = Id::new(1, 1);
    let ib = Id::new(2, 1);
    let inst = Id::new(3, 1);
    let tex = Id::new(4, 1);
    let pipe = Id::new(5, 1);

    let vb_data = f32_bytes(&[0.0, 0.0, 1.0, 0.0, 1.0, 1.0, 0.0, 1.0]);
    let ib_data = u16_bytes(&[0, 1, 2, 0, 2, 3]);
    let inst_data = f32_bytes(&[
        -0.5, -0.5, 0.5, 0.5, 1.0, 0.6, 0.1, 1.0,
        0.0, 0.0, 0.5, 0.5, 0.1, 0.9, 0.5, 1.0,
    ]);
    let mut pass_uni_f32 = Vec::new();
    pass_uni_f32.extend_from_slice(&identity_mat4());
    pass_uni_f32.extend_from_slice(&identity_mat4());
    pass_uni_f32.extend_from_slice(&[1.0, 0.25, 0.0, 0.0]);
    let pass_uni_bytes = f32_bytes(&pass_uni_f32);

    let mut cw = CmdWriter::new(sid);
    cw.window_create(win, window_kind::NORMAL, Id::NONE, [0.0, 0.0, w as f32, h as f32], false);
    cw.texture_create(tex, usage::SAMPLED, format::RGBA8, 4, 4, [1, 1], Attr::default());
    cw.texture_update_owned(tex, 0, [0, 0, 4, 4], 0, vec![0xFF; 4 * 4 * 4]);
    cw.buffer_create(vb, buffer_kind::VERTEX, vb_data.len() as u64, Attr::default());
    cw.buffer_update_owned(vb, 0, vb_data);
    cw.buffer_create(ib, buffer_kind::INDEX, ib_data.len() as u64, Attr::default());
    cw.buffer_update_owned(ib, 0, ib_data);
    cw.buffer_create(inst, buffer_kind::INSTANCE, inst_data.len() as u64, Attr::default());
    cw.buffer_update_owned(inst, 0, inst_data);

    let blob = CmdWriter::pipeline_blob(PipelineDesc::default(), &mkpint, &[], &[]);
    cw.pipeline_create(pipe, dialect::INTEL_XE, Attr::default(), &blob);

    // Submit 2 frames to verify double-buffered Intel Display `PLANE_SURF` flip alternation.
    for frame_no in 1u64..=2 {
        cw.frame_begin(frame_no, FrameMeta::default());
        let pass_u = cw.put_uniform_bytes(&pass_uni_bytes);
        let mut load = [pass_load::DONT_CARE; 5];
        load[0] = pass_load::CLEAR;
        let mut clear = [[0.0; 4]; 4];
        clear[0] = if frame_no == 1 {
            [0.2, 0.5, 0.8, 1.0]
        } else {
            [0.8, 0.3, 0.2, 1.0]
        };
        cw.pass(Pass {
            kind: pass_kind::DRAW,
            color: [Id::NONE; 4],
            depth: Id::NONE,
            load,
            clear,
            clear_depth: 1.0,
            viewport: [0.0, 0.0, w as f32, h as f32],
            dpi: 1.0,
            samples: 1,
            uniforms: pass_u,
            ..Default::default()
        });
        cw.draw(Draw {
            pipeline: pipe,
            vb,
            ib,
            index: [0, 6],
            inst: Inst::buffer(inst, 0, 2),
            flags: Draw::BLEND,
            scissor: [f32::NAN; 4],
            ..Default::default()
        });
        cw.frame_end(win, target::WINDOW);
    }
    hal.submit(&cw.buf());

    // Push pointer move + button press through InputPoller.
    {
        let mut q = input_q.lock().unwrap();
        q.push_back(VirtioInputEvent::new(EV_ABS, 0, 42));
        q.push_back(VirtioInputEvent::new(EV_ABS, 1, 24));
        q.push_back(VirtioInputEvent::new(EV_SYN, 0, 0));
        q.push_back(VirtioInputEvent::new(EV_KEY, 0x110, 1));
        q.push_back(VirtioInputEvent::new(EV_KEY, 0x110, 0));
    }

    let mut store = EventStore::new(sid, 64, 4096);
    let mut saw_pipe_ready = false;
    let mut frame_dones = 0u32;
    let mut saw_mouse_move = false;
    let mut saw_mouse_down = false;
    let mut saw_mouse_up = false;
    for _ in 0..4 {
        let mut buf = store.buf();
        let n = hal.pump(0, &mut buf);
        if n == 0 {
            break;
        }
        for (_, ev) in store.reader(n, buf.arena_len) {
            match ev {
                HalEvent::PipelineReady { pipeline } if pipeline == pipe => saw_pipe_ready = true,
                HalEvent::FrameDone { .. } => frame_dones += 1,
                HalEvent::MouseMove { x, y, .. } if x == 42.0 && y == 24.0 => saw_mouse_move = true,
                HalEvent::MouseDown { button: 0, .. } => saw_mouse_down = true,
                HalEvent::MouseUp { button: 0, .. } => saw_mouse_up = true,
                _ => {}
            }
        }
    }
    assert!(saw_pipe_ready, "PipelineReady must fire for MKPINT1 pipeline");
    assert_eq!(frame_dones, 2, "expected 2 FrameDone events");
    assert!(saw_mouse_move && saw_mouse_down && saw_mouse_up, "mouse events missing");

    // Verify hardware execution telemetry: 2 3DPRIMITIVE draws, 2 PLANE_SURF flips, 0 PPGTT faults.
    let executed = hw_probe.executed_draws();
    assert_eq!(executed.len(), 2, "expected 2 hardware 3DPRIMITIVE draws");
    let (_, _, _, rcs_fences, bcs_fences, _, display_flips, _) = hw_probe.stats();
    assert!(rcs_fences >= 3, "expected init + 2 frame RCS0 fences, got {rcs_fences}");
    assert!(bcs_fences >= 3, "expected init + 2 clear BCS0 fences, got {bcs_fences}");
    assert_eq!(display_flips, 2, "expected 2 double-buffered PLANE_SURF flips");
    assert!(hw_probe.ppgtt_faults().is_empty(), "unexpected Intel PPGTT faults");

    // Verify non-zero RGBA8 readback matching frame 2's clear color (0.8, 0.3, 0.2, 1.0).
    let pixels = hal.window_pixels(sid, Some(win)).expect("window_pixels");
    assert_eq!((pixels.w, pixels.h), (w, h));
    assert_eq!(pixels.rgba.len(), (w * h * 4) as usize);
    let (r, g, b, a) = (pixels.rgba[0], pixels.rgba[1], pixels.rgba[2], pixels.rgba[3]);
    assert!(
        r >= 200 && (70..=85).contains(&g) && (45..=60).contains(&b) && a == 255,
        "unexpected pixel RGBA=({r},{g},{b},{a})"
    );

    let hidden = makepad_hal::session::HiddenSession::new(&hal);
    let parent = hidden.id();
    let launch = hal.with_world(|world| world.start_domain(parent, 1, "app".into(), String::new()));
    let info = hal.open(&OpenReq { backend: backend_id::INTEL, parent, app_key: launch.app_key, ..Default::default() });
    let child = info.session;
    assert_eq!(child, launch.domain);
    let second = Id::new(1, 1);
    let mut create = CmdWriter::new(child);
    for window in [win, second] {
        create.window_create(window, window_kind::NORMAL, Id::NONE, [0., 0., 13., 7.], false);
    }
    hal.submit(&create.buf());
    assert!(hal.window_pixels(child, None).is_none());
    let draw = |frame, window, color| {
        let mut cmd = CmdWriter::new(child);
        cmd.frame_begin(frame, FrameMeta::default());
        cmd.pass(Pass { kind: pass_kind::DRAW, color: [Id::NONE; 4], depth: Id::NONE,
            load: [pass_load::CLEAR; 5], clear: [color; 4], ..Default::default() });
        cmd.frame_end(window, target::WINDOW);
        hal.submit(&cmd.buf());
    };
    draw(1, win, [0., 1., 0., 1.]);
    assert!(hal.window_pixels(child, Some(second)).is_none());
    draw(2, second, [1., 0., 0., 0.5]);
    let red = hal.window_pixels(child, Some(second)).unwrap();
    assert_eq!((red.w, red.h, red.rgba.len()), (13, 7, 13 * 7 * 4));
    assert!(red.rgba.chunks_exact(4).all(|p| p == [255, 0, 0, 128]));
    let mut resize = CmdWriter::new(parent);
    resize.child_geom(win, child, [21., 9.], 1.);
    hal.submit(&resize.buf());
    let old = hal.window_pixels(child, Some(win)).unwrap();
    assert_eq!((old.w, old.h), (13, 7));
    assert!(old.rgba.chunks_exact(4).all(|p| p == [0, 255, 0, 255]));
    draw(3, win, [0., 0., 1., 1.]);
    let new = hal.window_pixels(child, Some(win)).unwrap();
    assert_eq!((new.w, new.h), (21, 9));
    assert!(new.rgba.chunks_exact(4).all(|p| p == [0, 0, 255, 255]));
    assert_eq!(hal.window_pixels(child, Some(second)).unwrap().rgba, red.rgba);
    assert_eq!(hal.window_pixels(sid, Some(win)).unwrap().rgba, pixels.rgba);
    assert!(hal.window_pixels(sid, Some(second)).is_none());
    assert_eq!(hw_probe.stats().6, display_flips);
    assert!(hw_probe.ppgtt_faults().is_empty());
    let mut snap = CmdWriter::new(child);
    snap.snapshot(win, 42);
    snap.window_close(win);
    hal.submit(&snap.buf());
    assert!(hal.window_pixels(child, Some(win)).is_none());
    let mut events = EventStore::new(child, 64, 4096);
    let mut snapshots = 0;
    events.pump_events(&hal, 0, |_, event, leases| {
        if let HalEvent::Readback { req: 42, status, rect, .. } = event {
            assert_eq!((status, rect), (readback::OK, [0, 0, 21, 9]));
            assert_eq!(leases.len(), 1);
            assert_eq!(&*leases[0], new.rgba.as_slice());
            snapshots += 1;
        }
    });
    assert_eq!(snapshots, 1);
    drop(hidden);
    assert!(hal.window_pixels(child, Some(second)).is_none());

    // Both scanout slots contain the first window. LOAD by a new owner must
    // start from a clean buffer, including regions untouched by any draws.
    let mut switch = CmdWriter::new(sid);
    switch.window_create(second, window_kind::NORMAL, Id::NONE, [0., 0., w as f32, h as f32], false);
    switch.frame_begin(3, FrameMeta::default());
    switch.pass(Pass { kind: pass_kind::DRAW, color: [Id::NONE; 4], depth: Id::NONE,
        load: [pass_load::LOAD; 5], ..Default::default() });
    switch.frame_end(second, target::WINDOW);
    hal.submit(&switch.buf());
    assert!(hal.window_pixels(sid, Some(win)).is_none());
    let clean = hal.window_pixels(sid, Some(second)).unwrap();
    assert_eq!((clean.w, clean.h, clean.rgba.len()), (w, h, (w * h * 4) as usize));
    assert!(clean.rgba.iter().all(|&b| b == 0));
    assert_eq!(hw_probe.stats().6, display_flips + 1);
    assert!(hw_probe.ppgtt_faults().is_empty());
    assert!(hal.close(sid));
    hal.before_exit();
}

#[test]
fn pci_readback_validates_the_last_row_before_reading_dma() {
    use hal_pci_window::{pixels, Channels};
    for (w, h, stride, bytes) in [(0, 1, 4, 4), (1, 0, 4, 4), (2, 1, 4, 8), (1, 2, 8, 11)] {
        assert!(pixels(w, h, stride, Channels::Rgba, bytes, |_, _| panic!("invalid read")).is_none());
    }
    let dma = [3, 2, 1, 0, 0, 0, 0, 0, 6, 5, 4, 0];
    let px = pixels(1, 2, 8, Channels::Xrgb, dma.len(), |off, row| {
        row.copy_from_slice(&dma[off..off + row.len()]);
    }).unwrap();
    assert_eq!(px.rgba, [1, 2, 3, 255, 4, 5, 6, 255]);
}

#[test]
fn intel_backend_runs_across_gen12_xe_hpg_and_xe2() {
    for gen in [IntelGpuGen::Gen12XeLp, IntelGpuGen::XeHpg, IntelGpuGen::Xe2Hpg] {
        let arch = arch_for_gen(gen);
        let mkpint = compile_intel_quad(arch);
        let (w, h) = (64u32, 32u32);
        let stride = w * 4;

        let (hw, ggtt, alloc, dev_id, ggtt_bytes) =
            MockIntelHw::new(gen, 8 * 1024 * 1024, w, h);
        let hw_probe = hw.clone();
        let hal = Hal::new();
        let setup = Mutex::new(Some((
            TestSend(hw),
            TestSend(ggtt),
            TestSend(alloc),
            dev_id,
            ggtt_bytes,
        )));
        hal.register_backend(
            backend_id::INTEL,
            Box::new(move |_ctx: &BackendCtx| {
                let (hw, ggtt, alloc, dev_id, ggtt_bytes) =
                    setup.lock().unwrap().take().ok_or("already opened")?;
                let clock = TestSend(FakeClock::default());
                let mut dev = IntelDevice::init(hw, ggtt, ggtt_bytes, &clock, alloc, dev_id)
                    .map_err(|e| format!("{e:?}"))?;
                let fb_buf = dev.alloc.alloc_gpu((stride * h) as usize, PAGE_SIZE).ok_or("fb OOM")?;
                let fb = FbTarget {
                    buf: fb_buf,
                    ggtt_offset: None,
                    width: w,
                    height: h,
                    stride_bytes: stride,
                    format: ColorTargetFormat::Bgra8888Linear,
                    owned: true,
                };
                let backend = IntelBackend::from_device(dev, clock, hal_intel::NoInput, fb)?;
                Ok(Box::new(backend) as Box<dyn Backend>)
            }),
        );

        let info = hal.open(&OpenReq {
            backend: backend_id::INTEL,
            app_key: 0x8086_2222,
            flags: 0,
            dpi_hint: 1.0,
            parent: 0,
        });
        assert_ne!(info.session, 0, "{gen:?}: open failed");
        assert_eq!((info.backend, info.dialect), (backend_id::INTEL, dialect::INTEL_XE));

        let sid = info.session;
        let win = Id::new(0, 1);
        let vb = Id::new(1, 1);
        let inst = Id::new(2, 1);
        let pipe = Id::new(3, 1);
        let vb_data = f32_bytes(&[0.0, 0.0, 1.0, 0.0, 1.0, 1.0]);
        let inst_data = f32_bytes(&[0.0, 0.0, 1.0, 1.0, 0.3, 0.7, 0.9, 1.0]);
        let mut uni = Vec::new();
        uni.extend_from_slice(&identity_mat4());
        uni.extend_from_slice(&identity_mat4());
        uni.extend_from_slice(&[1.0, 0.0, 0.0, 0.0]);
        let uni_bytes = f32_bytes(&uni);

        let mut cw = CmdWriter::new(sid);
        cw.window_create(win, window_kind::NORMAL, Id::NONE, [0.0, 0.0, w as f32, h as f32], false);
        cw.buffer_create(vb, buffer_kind::VERTEX, vb_data.len() as u64, Attr::default());
        cw.buffer_update_owned(vb, 0, vb_data);
        cw.buffer_create(inst, buffer_kind::INSTANCE, inst_data.len() as u64, Attr::default());
        cw.buffer_update_owned(inst, 0, inst_data);
        let blob = CmdWriter::pipeline_blob(PipelineDesc::default(), &mkpint, &[], &[]);
        cw.pipeline_create(pipe, dialect::INTEL_XE, Attr::default(), &blob);
        cw.frame_begin(1, FrameMeta::default());
        let pu = cw.put_uniform_bytes(&uni_bytes);
        let mut load = [pass_load::DONT_CARE; 5];
        load[0] = pass_load::CLEAR;
        let mut clear = [[0.0; 4]; 4];
        clear[0] = [0.1, 0.9, 0.4, 1.0];
        cw.pass(Pass {
            kind: pass_kind::DRAW,
            color: [Id::NONE; 4],
            depth: Id::NONE,
            load,
            clear,
            clear_depth: 1.0,
            viewport: [0.0, 0.0, w as f32, h as f32],
            dpi: 1.0,
            samples: 1,
            uniforms: pu,
            ..Default::default()
        });
        cw.draw(Draw {
            pipeline: pipe,
            vb,
            ib: Id::NONE,
            index: [0, 3],
            inst: Inst::buffer(inst, 0, 1),
            flags: 0,
            scissor: [f32::NAN; 4],
            ..Default::default()
        });
        cw.frame_end(win, target::WINDOW);
        hal.submit(&cw.buf());

        assert_eq!(hw_probe.executed_draws().len(), 1, "{gen:?}: draw missing");
        let px = hal.window_pixels(sid, Some(win)).expect("pixels");
        assert!(px.rgba[1] >= 220 && px.rgba[3] == 255, "{gen:?}: unexpected clear pixel");

        // Frames of draws in two instance ranges each, on a backend that has seen as many.
        let mut costs = [0; 3];
        for (cost, (frame, draws)) in costs.iter_mut().zip([(2, 33), (3, 1), (4, 33)]) {
            let mut cw = CmdWriter::new(sid);
            cw.frame_begin(frame, FrameMeta::default());
            let uniforms = cw.put_uniform_bytes(&uni_bytes);
            cw.pass(Pass { kind: pass_kind::DRAW, color: [Id::NONE; 4], depth: Id::NONE, load, clear,
                viewport: [0.0, 0.0, w as f32, h as f32], dpi: 1.0, samples: 1, uniforms, ..Default::default() });
            for _ in 0..draws {
                let inst_ranges = cw.put_pairs(&[[0, 1], [0, 1]]);
                cw.draw(Draw { pipeline: pipe, vb, ib: Id::NONE, index: [0, 3], inst: Inst::buffer(inst, 0, 1),
                    inst_ranges, scissor: [f32::NAN; 4], ..Default::default() });
            }
            cw.frame_end(win, target::WINDOW);
            let cmds = cw.buf();
            let before = ALLOCATIONS.get();
            hal.submit(&cmds);
            *cost = ALLOCATIONS.get() - before;
        }
        assert_eq!(hw_probe.executed_draws().len(), 1 + 2 * (33 + 1 + 33), "{gen:?}");
        let [_, one, many] = costs;
        println!("{gen:?}: allocations of a frame of 1 draw {one}, of 33 draws {many}");
        // The mock reads each batch of commands into a list that grows: that is all there is.
        assert!(many < one + 32, "{gen:?}: 32 more draws took {} allocations", many - one);
        assert!(hal.close(sid));
        hal.before_exit();
    }
}
