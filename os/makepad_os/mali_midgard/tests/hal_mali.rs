//! Host integration tests for `os/makepad_os/jit_host/src/hal_mali.rs`, driving the real
//! `MaliBackend` on `makepad_os_mali::mock::MockMaliHw` with a compiled `MKPMAL1` `DrawQuad`
//! shader, `CmdWriter` `FramePacket`, and live FT5422 touch input events.
//!
//! Run with:
//! `RUSTFLAGS="--cfg makepad_os" cargo test --manifest-path os/makepad_os/mali_midgard/Cargo.toml --test hal_mali`
#![cfg(makepad_os)]

#[allow(dead_code)]
#[path = "../../jit_host/src/hal_mali.rs"]
mod hal_mali;

use std::collections::VecDeque;
use std::sync::{mpsc, Arc, Mutex};
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::time::{Duration, Instant};

use dho900_input::ft5422::{
    ABS_MT_POSITION_X, ABS_MT_POSITION_Y, ABS_MT_SLOT, ABS_MT_TRACKING_ID, ABS_X, ABS_Y,
    BTN_TOUCH, SYN_REPORT,
};
use hal_mali::{BootHandoff, FbTarget, InputPoller, MaliBackend, VopPresenter};
use makepad_hal::buffers::{CmdWriter, EventStore};
use makepad_hal::events::HalEvent;
use makepad_hal::types::*;
use makepad_hal::{Backend, BackendCtx, Hal};
use makepad_os_core::abi::{VirtioInputEvent, EV_ABS, EV_KEY, EV_SYN};
use makepad_os_mali::desc::{ColorTargetFormat, JobType};
use makepad_os_mali::jm::MaliDevice;
use makepad_os_mali::mmu::PAGE_SIZE;
use makepad_os_mali::mock::{FakeClock, MockMaliHw};
use makepad_os_core::drv::Mmio;
use makepad_os_mali::mock::MockGpuAlloc;
use makepad_os_mali::regs::job;
use makepad_os_mali::{GpuAlloc, GpuBuf};
use makepad_os_mali_midgard::shader_cache::MidgardShaderCache;
use rk3399_display::vop::{bits, reg};
use makepad_os_mali_midgard::binary::MaliDrawBinary;
use makepad_script::shader_backend::ShaderBackend;
use makepad_script::shader_ir_draw::{compile_draw_shader_ir_with, IrCompileOptions};
use makepad_script::{ScriptMod, ScriptVm, ScriptVmBase, ScriptVmHost};

// Count per thread so the harness, other tests and the application pump are
// independent of the two measured paths. Const TLS needs no allocation.
use std::alloc::{GlobalAlloc, Layout, System};
use std::cell::Cell;
thread_local! { static ALLOCS: Cell<usize> = const { Cell::new(0) }; }
struct CountingAllocator;
// SAFETY: every allocation and deallocation is forwarded unchanged to System.
unsafe impl GlobalAlloc for CountingAllocator {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        ALLOCS.set(ALLOCS.get().wrapping_add(1));
        unsafe { System.alloc(layout) }
    }
    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        unsafe { System.dealloc(ptr, layout) }
    }
}
#[global_allocator]
static ALLOCATOR: CountingAllocator = CountingAllocator;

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

fn compile_midgard_quad(cache: Option<&MidgardShaderCache>) -> Vec<u8> {
    let mut host = ScriptVmHost::new(0i32, ());
    let mut vm = ScriptVm { host: host.host_context(), bx: Box::new(ScriptVmBase::new()) };
    vm.capture_errors();
    let value = vm.eval(ScriptMod::new("", "", "test_quad.splash", 0, 0, TEST_DRAW_QUAD, &[]));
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
    let raw = match cache {
        Some(cache) => cache.compile_or_lookup(&output, &mut ir, &vm),
        None => MaliDrawBinary::compile_dialect(&output, &mut ir, &vm),
    }.expect("MKPMAL1 compile");
    let bin = MaliDrawBinary::decode(&raw).expect("MKPMAL1 decode");
    assert!(bin.geometry_words == 2 && bin.instance_words == 8);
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

const WAIT: Duration = Duration::from_secs(3);
const WIN: Id = Id::new(0, 1);
const TEX: Id = Id::new(1, 1);
const W: u32 = 128;
const H: u32 = 64;

/// Only the test can raise FS. A real swapchain and its W1C logic run on the worker.
#[derive(Clone, Default)]
struct Panel(Arc<AtomicBool>);
impl Mmio for Panel {
    fn r32(&self, off: u32) -> u32 {
        if off == reg::INTR_RAW_STATUS0 && self.0.load(Ordering::Acquire) {
            bits::INTR_FS
        } else {
            0
        }
    }
    fn w32(&self, off: u32, v: u32) {
        if off == reg::INTR_CLEAR0 && v & bits::INTR_FS != 0 {
            self.0.store(false, Ordering::Release);
        }
    }
    fn r8(&self, _: u32) -> u8 {
        unreachable!()
    }
    fn r16(&self, _: u32) -> u16 {
        unreachable!()
    }
    fn w8(&self, _: u32, _: u8) {
        unreachable!()
    }
    fn w16(&self, _: u32, _: u16) {
        unreachable!()
    }
}

struct JobGate {
    entered: mpsc::Receiver<()>,
    release: mpsc::Sender<()>,
}

struct PausableGpu {
    hw: MockMaliHw,
    pause: Mutex<Option<(mpsc::Sender<()>, mpsc::Receiver<()>)>>,
    stuck: Arc<AtomicBool>,
}
impl Mmio for PausableGpu {
    fn r8(&self, off: u32) -> u8 {
        self.hw.r8(off)
    }
    fn r16(&self, off: u32) -> u16 {
        self.hw.r16(off)
    }
    fn r32(&self, off: u32) -> u32 {
        self.hw.r32(off)
    }
    fn w8(&self, off: u32, v: u8) {
        self.hw.w8(off, v);
    }
    fn w16(&self, off: u32, v: u16) {
        self.hw.w16(off, v);
    }
    fn w32(&self, off: u32, v: u32) {
        if off == job::js_reg(0, job::JS_COMMAND_NEXT) && v == job::CMD_START {
            if let Some((entered, release)) = self.pause.lock().unwrap().take() {
                let _ = entered.send(());
                // A failed assertion in the test drops the sender and releases the worker.
                let _ = release.recv_timeout(WAIT);
            }
            if self.stuck.load(Ordering::Acquire) {
                self.hw.set_reg(job::js_reg(0, job::JS_STATUS), makepad_os_mali::JsStatus::RAW_ACTIVE);
                self.hw.set_reg(job::JOB_IRQ_RAWSTAT, job::irq_done(0));
                return;
            }
        }
        // The register simulator records an ever-growing job trace and emulates
        // silicon in software. Exclude only those MMIO implementation allocations.
        let before = ALLOCS.get();
        self.hw.w32(off, v);
        ALLOCS.set(before);
    }
}

#[derive(Clone)]
struct TrackingAlloc {
    alloc: MockGpuAlloc,
    freed: Arc<Mutex<Vec<u64>>>,
}
impl GpuAlloc for TrackingAlloc {
    fn alloc_gpu(&mut self, size: usize, align: usize) -> Option<GpuBuf> {
        self.alloc.alloc_gpu(size, align)
    }
    fn free_gpu(&mut self, buf: GpuBuf) {
        self.freed.lock().unwrap().push(buf.pa);
        self.alloc.free_gpu(buf);
    }
    fn read_buf(&self, buf: &GpuBuf, off: usize, dst: &mut [u8]) {
        self.alloc.read_buf(buf, off, dst);
    }
    fn write_buf(&mut self, buf: &GpuBuf, off: usize, src: &[u8]) {
        self.alloc.write_buf(buf, off, src);
    }
}

struct Rig {
    boot_fb_pa: u64,
    hal: Arc<Hal>,
    info: HalInfo,
    input: Arc<Mutex<VecDeque<VirtioInputEvent>>>,
    hw: MockMaliHw,
    panel: Panel,
    freed: Arc<Mutex<Vec<u64>>>,
    gate: JobGate,
    stuck: Arc<AtomicBool>,
}

impl Rig {
    fn new(paused: bool, cache: Option<Arc<MidgardShaderCache>>) -> Self {
        Self::new_inner(paused, cache, Some(Arc::new(BootHandoff::new())))
    }

    fn new_global(paused: bool, cache: Option<Arc<MidgardShaderCache>>) -> Self {
        Self::new_inner(paused, cache, None)
    }

    fn new_inner(paused: bool, cache: Option<Arc<MidgardShaderCache>>, handoff: Option<Arc<BootHandoff>>) -> Self {
        let (hw, alloc) = MockMaliHw::new(16 * 1024 * 1024);
        let input = Arc::new(Mutex::new(VecDeque::new()));
        let input_q = input.clone();
        let panel = Panel::default();
        let vop = panel.clone();
        let freed = Arc::new(Mutex::new(Vec::new()));
        let (entered_tx, entered) = mpsc::channel();
        let (release, release_rx) = mpsc::channel();
        let stuck = Arc::new(AtomicBool::new(false));
        let mmio = PausableGpu { hw: hw.clone(), stuck: stuck.clone(), pause: Mutex::new(paused.then_some((entered_tx, release_rx))) };
        let alloc = TrackingAlloc { alloc, freed: freed.clone() };
        let boot_fb_pa = Arc::new(AtomicU64::new(0));
        let boot_fb = boot_fb_pa.clone();
        let setup = Mutex::new(Some((mmio, alloc)));
        let hal = Hal::new();
        hal.register_backend(
            backend_id::MALI,
            Box::new(move |ctx: &BackendCtx| {
                let (hw, alloc) = setup.lock().unwrap().take().ok_or("already opened")?;
                let clock = FakeClock::default();
                let mut dev = MaliDevice::init(hw, &clock, alloc).map_err(|e| format!("{e:?}"))?;
                let buf = dev.alloc.alloc_gpu((W * H * 4) as usize, PAGE_SIZE).ok_or("fb OOM")?;
                boot_fb.store(buf.pa, Ordering::Release);
                let fb = FbTarget {
                    buf,
                    width: W,
                    height: H,
                    stride_bytes: W * 4,
                    format: ColorTargetFormat::Bgra8888Linear,
                    owned: true,
                };
                let backend = match &handoff {
                    Some(h) => MaliBackend::from_device_with_handoff(
                        dev,
                        clock,
                        QueueInput(input_q.clone()),
                        fb,
                        |bus| VopPresenter::new(vop.clone(), bus),
                        Some(ctx.sessions.clone()),
                        cache.clone(),
                        h.clone(),
                    )?,
                    None => MaliBackend::from_device(
                        dev,
                        clock,
                        QueueInput(input_q.clone()),
                        fb,
                        |bus| VopPresenter::new(vop.clone(), bus),
                        Some(ctx.sessions.clone()),
                        cache.clone(),
                    )?,
                };
                Ok(Box::new(backend) as Box<dyn Backend>)
            }),
        );
        let info =
            hal.open(&OpenReq { backend: backend_id::AUTO, app_key: 0xD50, dpi_hint: 1.0, ..Default::default() });
        assert_eq!(info.backend, backend_id::MALI);
        Self { boot_fb_pa: boot_fb_pa.load(Ordering::Acquire), hal, info, input, hw, panel, freed, stuck, gate: JobGate { entered, release } }
    }

    fn window(&self) -> CmdWriter {
        let mut w = CmdWriter::new(self.info.session);
        w.window_create(WIN, window_kind::NORMAL, Id::NONE, [0.0, 0.0, W as f32, H as f32], false);
        w
    }
}

fn clear_frame(w: &mut CmdWriter, frame: u64) {
    w.frame_begin(frame, FrameMeta::default());
    let mut load = [pass_load::DONT_CARE; 5];
    load[0] = pass_load::CLEAR;
    w.pass(Pass {
        kind: pass_kind::DRAW,
        color: [Id::NONE; 4],
        depth: Id::NONE,
        load,
        clear: [[1.0, 0.0, 0.0, 1.0]; 4],
        samples: 1,
        dpi: 1.0,
        ..Default::default()
    });
    w.frame_end(WIN, target::WINDOW);
}

fn quad_commands(sid: u32, mkpmal: &[u8]) -> CmdWriter {
    let mut cw = quad_resources(sid, mkpmal);
    draw_quad(&mut cw, 1, 0, 2);
    cw
}

fn quad_resources(sid: u32, mkpmal: &[u8]) -> CmdWriter {
    let (w,h) = (W,H);
    let win = Id::new(0, 1);
    let vb = Id::new(1, 1);
    let ib = Id::new(2, 1);
    let inst = Id::new(3, 1);
    let tex = Id::new(4, 1);
    let pipe = Id::new(5, 1);

    // 4 unit quad vertices (vec2f) + 6 u16 indices + 2 instances (rect_pos, rect_size, color).
    let vb_data = f32_bytes(&[0.0, 0.0, 1.0, 0.0, 1.0, 1.0, 0.0, 1.0]);
    let ib_data = u16_bytes(&[0, 1, 2, 0, 2, 3]);
    let inst_data = f32_bytes(&[
        -0.5, -0.5, 0.5, 0.5, 1.0, 0.8, 0.0, 1.0,
        0.0, 0.0, 0.5, 0.5, 0.0, 0.8, 1.0, 1.0,
    ]);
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

    let blob = CmdWriter::pipeline_blob(PipelineDesc::default(), mkpmal, &[], &[]);
    cw.pipeline_create(pipe, dialect::MIDGARD, Attr::default(), &blob);

    cw
}

fn draw_quad(cw: &mut CmdWriter, frame: u64, first: u32, count: u32) {
    let (w, h) = (W, H);
    let mut pass_uni_f32 = Vec::new();
    pass_uni_f32.extend_from_slice(&identity_mat4());
    pass_uni_f32.extend_from_slice(&identity_mat4());
    pass_uni_f32.extend_from_slice(&[1.0, 0.5, 0.0, 0.0]);
    let pass_uni_bytes = f32_bytes(&pass_uni_f32);

    cw.frame_begin(frame, FrameMeta::default());
    let pass_u = cw.put_uniform_bytes(&pass_uni_bytes);
    let mut load = [pass_load::DONT_CARE; 5];
    load[0] = pass_load::CLEAR;
    let mut clear = [[0.0; 4]; 4];
    clear[0] = [0.2, 0.5, 0.8, 1.0];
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
        pipeline: Id::new(5, 1),
        vb: Id::new(1, 1),
        ib: Id::new(2, 1),
        index: [0, 6],
        inst: Inst::buffer(Id::new(3, 1), first, count),
        flags: Draw::BLEND,
        scissor: [f32::NAN; 4],
        ..Default::default()
    });
    cw.frame_end(WIN, target::WINDOW);
}

#[test]
fn mali_backend_submits_draw_quad_frame_and_delivers_frame_done_and_pixels() {
    let mkpmal = compile_midgard_quad(None);
    let rig = Rig::new(false, None);
    let (w,h) = (W,H);
    let hal = &rig.hal;
    let input_q = &rig.input;
    let hw_probe = &rig.hw;
    let info = &rig.info;
    assert_ne!(info.session, 0);
    assert_eq!(info.backend, backend_id::MALI);
    assert_eq!(info.dialect, dialect::MIDGARD);
    assert_eq!(info.device_name(), "ARM Mali-T860 MP4");
    assert_eq!(info.max_window, [w, h]);
    assert_ne!(info.flags & info_flags::DIRECT_DISPLAY, 0);
    assert_ne!(info.flags & info_flags::DISPLAY_CLOCK, 0);

    let sid = info.session;
    let pipe = Id::new(5, 1);
    let cw = quad_commands(sid, &mkpmal);
    hal.submit(&cw.buf());

    // Push a synthetic FT5422 touch-down frame and pump events.
    {
        let mut q = input_q.lock().unwrap();
        q.push_back(VirtioInputEvent::new(EV_ABS, ABS_MT_SLOT, 0));
        q.push_back(VirtioInputEvent::new(EV_ABS, ABS_MT_TRACKING_ID, 1));
        q.push_back(VirtioInputEvent::new(EV_ABS, ABS_MT_POSITION_X, 64));
        q.push_back(VirtioInputEvent::new(EV_ABS, ABS_MT_POSITION_Y, 32));
        q.push_back(VirtioInputEvent::new(EV_KEY, BTN_TOUCH, 1));
        q.push_back(VirtioInputEvent::new(EV_ABS, ABS_X, 64));
        q.push_back(VirtioInputEvent::new(EV_ABS, ABS_Y, 32));
        q.push_back(VirtioInputEvent::new(EV_SYN, SYN_REPORT, 0));
    }

    // FIFO host read waits for GPU completion even on a halted panel.
    let px = hal.window_pixels(sid, None).expect("window_pixels");
    let mut store = EventStore::new(sid, 32, 2048);
    let (mut saw_pipe_ready, mut saw_frame_done, mut saw_touch, mut saw_mouse_down) = (false, false, false, false);
    loop {
        let mut buf = store.buf();
        let n = hal.pump(0, &mut buf);
        if n == 0 {
            break;
        }
        for (_, ev) in store.reader(n, buf.arena_len) {
            match ev {
                HalEvent::PipelineReady { pipeline } if pipeline == pipe => saw_pipe_ready = true,
                HalEvent::FrameDone { frame: 1, .. } => saw_frame_done = true,
                HalEvent::Touch { count, .. } if count == 1 => saw_touch = true,
                HalEvent::MouseDown { x, y, button: 1, .. } if x == 64.0 && y == 32.0 => saw_mouse_down = true,
                _ => {}
            }
        }
    }

    assert!(saw_pipe_ready, "PipelineReady must fire for MKPMAL1 pipeline");
    assert!(saw_frame_done, "FrameDone must fire after Mali-T860 JS0 completion");
    assert!(saw_touch, "FT5422 touch event must reach session");
    assert!(saw_mouse_down, "FT5422 single-touch MouseDown must reach session");

    // Verify MockMaliHw executed the full VERTEX -> TILER -> FRAGMENT Midgard job chain.
    let jobs = hw_probe.executed_jobs();
    assert_eq!(jobs.len(), 3, "expected VERTEX -> TILER -> FRAGMENT, got {jobs:?}");
    assert_eq!(jobs[0].job_type, JobType::Vertex);
    assert_eq!(jobs[1].job_type, JobType::Tiler);
    assert_eq!(jobs[2].job_type, JobType::Fragment);

    // Verify non-zero rendered framebuffer pixels read back cleanly as RGBA8.
    assert_eq!((px.w, px.h, px.rgba.len()), (w, h, (w * h * 4) as usize));
    let expected = [51u8, 128, 204, 255]; // [0.2, 0.5, 0.8, 1.0] -> RGBA8
    assert_eq!(&px.rgba[0..4], &expected, "first framebuffer pixel must match rendered clear");
    let last = ((h - 1) * w + (w - 1)) as usize * 4;
    assert_eq!(&px.rgba[last..last + 4], &expected, "last framebuffer pixel must match rendered clear");
    assert!(px.rgba.iter().any(|&b| b != 0), "framebuffer pixels must be non-zero");

    assert!(hal.close(sid));
    hal.before_exit();
}

impl Rig {
    fn pump(&self, timeout: Duration, mut visit: impl FnMut(HalEvent<'_>)) {
        let mut store = EventStore::new(self.info.session, 128, 4096);
        let mut buf = store.buf();
        let n = self.hal.pump(timeout.as_nanos() as u64, &mut buf);
        for (_, ev) in store.reader(n, buf.arena_len) {
            visit(ev);
        }
    }

    fn until(&self, mut visit: impl FnMut(HalEvent<'_>) -> bool) {
        let deadline = Instant::now() + WAIT;
        let mut done = false;
        while !done {
            let remaining = deadline.saturating_duration_since(Instant::now());
            assert!(!remaining.is_zero(), "timed out waiting for HAL event");
            self.pump(remaining, |e| done |= visit(e));
        }
    }

    /// The mock GPU stops before the first fragment job touches its render target.
    fn begin_texture_frame(&self) -> u64 {
        let mut w = self.window();
        w.texture_create(TEX, usage::RENDER_TARGET | usage::SAMPLED, format::BGRA8, 3, 2, [1, 1], Attr::default());
        w.texture_update_owned(TEX, 0, [0, 0, 3, 2], 0, vec![17; 24]);
        w.texture_share(TEX);
        w.frame_begin(1, FrameMeta::default());
        let mut load = [pass_load::DONT_CARE; 5];
        load[0] = pass_load::CLEAR;
        for color in [TEX, Id::NONE] {
            w.pass(Pass {
                kind: pass_kind::DRAW,
                color: [color, Id::NONE, Id::NONE, Id::NONE],
                load,
                clear: [[1.0, 0.0, 0.0, 1.0]; 4],
                samples: 1,
                dpi: 1.0,
                ..Default::default()
            });
        }
        w.frame_end(WIN, target::WINDOW);
        self.hal.submit(&w.buf());
        self.gate.entered.recv_timeout(WAIT).expect("GPU reached JS0");
        let mut pa = None;
        self.pump(Duration::ZERO, |e| {
            if let HalEvent::TextureShared { texture: TEX, handle } = e {
                pa = Some(handle);
            }
        });
        pa.expect("texture has shared storage")
    }
}

#[test]
fn async_upload_never_corrupts_in_flight_frame() {
    let rig = Rig::new(true, None);
    let pa = rig.begin_texture_frame();
    let mut w = CmdWriter::new(rig.info.session);
    w.texture_readback(TEX, 10, [2, 0, u32::MAX, 2]);
    // Two BGRA rows, each one pixel wide, in a three-pixel texture with padded stride.
    w.texture_update_owned(TEX, 0, [2, 0, 1, 2], 0, vec![1, 2, 3, 4, 5, 6, 7, 8]);
    w.texture_readback(TEX, 11, [2, 0, u32::MAX, 2]);
    w.snapshot(WIN, 12);
    w.texture_readback(TEX, 13, [3, 0, 1, 1]);
    rig.hal.submit(&w.buf());

    let mut invalid = false;
    rig.pump(Duration::ZERO, |e| {
        if let HalEvent::Readback { req, status, .. } = e {
            assert_eq!((req, status), (13, readback::FAILED), "only an invalid request can finish inline");
            invalid = true;
        }
    });
    assert!(invalid, "out-of-bounds origin fails immediately");
    assert_eq!(
        rig.hw.ram().lock().unwrap().read_u32_pa(pa + 8),
        Some(0x11111111),
        "queued update must not modify the active job's DMA storage"
    );
    rig.gate.release.send(()).expect("submit and pump must return while JS0 is paused");

    let mut requests = Vec::new();
    rig.until(|e| {
        if let HalEvent::Readback { req, status, rect, lease } = e {
            assert_eq!(status, readback::OK);
            // SAFETY: this test is the sole consumer of this event's lease.
            let bytes = unsafe { makepad_hal::lease::Held::from_payload(lease) }.unwrap();
            match req {
                10 => {
                    assert_eq!(rect, [2, 0, 1, 2]);
                    assert_eq!(&*bytes, &[255, 0, 0, 255, 255, 0, 0, 255]);
                }
                11 => {
                    assert_eq!(rect, [2, 0, 1, 2]);
                    assert_eq!(&*bytes, &[3, 2, 1, 4, 7, 6, 5, 8]);
                }
                12 => {
                    assert_eq!(rect, [0, 0, W, H]);
                    assert_eq!(bytes.len(), (W * H * 4) as usize);
                    assert_eq!(&bytes[..4], &[255, 0, 0, 255]);
                }
                _ => panic!("unexpected readback {req}"),
            }
            requests.push(req);
        }
        requests.len() == 3
    });
    assert_eq!(requests, [10, 11, 12], "readbacks observe commands in FIFO order");
}

#[test]
fn deferred_retire_prevents_use_after_free() {
    let rig = Rig::new(true, None);
    let pa = rig.begin_texture_frame();
    let mut w = CmdWriter::new(rig.info.session);
    w.texture_readback(TEX, 1, [0, 0, 1, 1]);
    w.texture_destroy(TEX);
    clear_frame(&mut w, 2);
    rig.hal.submit(&w.buf());
    assert!(!rig.freed.lock().unwrap().contains(&pa), "retired target still belongs to JS0");
    rig.gate.release.send(()).unwrap();
    let _ = rig.hal.window_pixels(rig.info.session, None).expect("FIFO host read behind both frames");
    assert_eq!(rig.freed.lock().unwrap().iter().filter(|&&b| b == pa).count(), 1);
    rig.until(|e| match e {
        HalEvent::Readback { req: 1, status, lease, .. } => {
            assert_eq!(status, readback::OK);
            // SAFETY: this test consumes the queued readback exactly once.
            let bytes = unsafe { makepad_hal::lease::Held::from_payload(lease) }.unwrap();
            assert_eq!(&*bytes, &[255, 0, 0, 255], "read finished before target retirement");
            true
        }
        _ => false,
    });
}

#[test]
fn completes_inline_false_delivers_ordered_frame_done() {
    let rig = Rig::new(true, None);
    let mut w = rig.window();
    for frame in 1..=4 {
        clear_frame(&mut w, frame);
    }
    rig.hal.submit(&w.buf());
    rig.gate.entered.recv_timeout(WAIT).expect("first JS0");
    rig.pump(Duration::ZERO, |e| assert!(!matches!(e, HalEvent::FrameDone { .. }), "inline FrameDone"));
    rig.gate.release.send(()).unwrap();
    let _ = rig.hal.window_pixels(rig.info.session, None).expect("read behind all four frames");
    // Delivery also runs at submit entry when the application doesn't pump.
    rig.hal.submit(&CmdWriter::new(rig.info.session).buf());
    assert_eq!(rig.hal.with_world(|w| w.session(rig.info.session).unwrap().last_frame_done), 4);
    let mut frames = Vec::new();
    rig.pump(Duration::ZERO, |e| {
        if let HalEvent::FrameDone { frame, .. } = e {
            frames.push(frame);
        }
    });
    assert_eq!(frames, [1, 2, 3, 4]);
}

#[test]
fn halted_panel_completes_frame_done_without_window_presented_until_fs() {
    let dir = std::env::temp_dir().join(format!("mali-first-present-{}-{}", std::process::id(), clock_ns()));
    std::fs::create_dir(&dir).unwrap();
    let path = dir.join("midgard_shaders.bin");
    let cache = Arc::new(MidgardShaderCache::open(&path, 1, makepad_os_mali::GPU_ID_T860_R2P0));
    compile_midgard_quad(Some(&cache));
    let rig = Rig::new(false, Some(cache));
    let sid = rig.info.session;
    let mut w = rig.window();
    clear_frame(&mut w, 1);
    rig.hal.submit(&w.buf());
    rig.until(|e| matches!(e, HalEvent::FrameDone { frame: 1, .. }));
    let presented = || rig.hal.with_world(|w| w.session(sid).unwrap().stats.window_frames);
    assert_eq!(presented(), 0, "CFG_DONE alone cannot open the presentation gate");
    assert!(!path.exists(), "cache flushed before physical FS");

    rig.panel.0.store(true, Ordering::Release);
    let deadline = Instant::now() + WAIT;
    while presented() == 0 {
        let remaining = deadline.saturating_duration_since(Instant::now());
        assert!(!remaining.is_zero(), "worker missed idle frame-start");
        rig.pump(remaining, |_| {});
    }
    assert_eq!(presented(), 1);
    rig.hal.before_exit();
    assert_eq!(&std::fs::read(&path).unwrap()[..8], b"MKPMCA01");
    std::fs::remove_file(path).unwrap();
    std::fs::remove_dir(dir).unwrap();
}

fn direct_backend(paused: bool) -> (MaliBackend<MockGpuAlloc, hal_mali::NoInput>, MockMaliHw, JobGate) {
    let (hw, alloc) = MockMaliHw::new(16 << 20);
    let (entered_tx, entered) = mpsc::channel();
    let (release, release_rx) = mpsc::channel();
    let gpu = PausableGpu {
        hw: hw.clone(), stuck: Default::default(),
        pause: Mutex::new(paused.then_some((entered_tx, release_rx))),
    };
    let clock = FakeClock::default();
    let mut dev = MaliDevice::init(gpu, &clock, alloc).unwrap();
    let fb = FbTarget {
        buf: dev.alloc.alloc_gpu((W * H * 4) as usize, PAGE_SIZE).unwrap(),
        width: W, height: H, stride_bytes: W * 4,
        format: ColorTargetFormat::Bgra8888Linear, owned: true,
    };
    let backend = MaliBackend::from_device_with_handoff(dev, clock, hal_mali::NoInput, fb,
        |b| VopPresenter::new(Panel::default(), b), None, None, Arc::new(BootHandoff::new())).unwrap();
    (backend, hw, JobGate { entered, release })
}

#[test]
fn mali_vb_ib_skips_cpu_shadow() {
    use makepad_hal::session::World;
    use makepad_os_mali::regs::mmu;
    let (mut backend, hw, _gate) = direct_backend(false);
    let mut world = World::new();
    let sid = world.open(1);
    let (vb, ib, inst, uniform) = (Id::new(1, 1), Id::new(2, 1), Id::new(3, 1), Id::new(6, 1));
    let mut cmd = quad_resources(sid, &compile_midgard_quad(None));
    let patch = f32_bytes(&[0.75]);
    cmd.buffer_update_owned(vb, 8, patch);
    cmd.buffer_create(uniform, buffer_kind::UNIFORM, 16, Attr::default());
    draw_quad(&mut cmd, 1, 0, 2);
    // SAFETY: cmd owns the payloads until submit returns.
    backend.submit(&mut world, sid, &unsafe { cmd.buf().view().unwrap() });
    let pixels = backend.window_pixels(&mut world, sid, Some(WIN)).unwrap();
    backend.step(&mut world, sid);
    let session = world.session(sid).unwrap();
    assert_eq!(session.last_frame_done, 1);
    assert_eq!((session.stats.failed_frames, session.stats.skipped_draws, session.stats.bad_args), (0, 0, 0));
    let expected_vb = f32_bytes(&[0.0, 0.0, 0.75, 0.0, 1.0, 1.0, 0.0, 1.0]);
    let expected_ib = u16_bytes(&[0, 1, 2, 0, 2, 3]);
    for (id, expected) in [(vb, expected_vb), (ib, expected_ib)] {
        let (shadow, gpu) = backend.buffer_storage(sid, id).unwrap();
        assert!(!shadow);
        let mut got = vec![0; expected.len()];
        assert!(hw.ram().lock().unwrap().read_pa(gpu.unwrap().pa, &mut got));
        assert_eq!(got, expected);
    }
    assert!(matches!(backend.buffer_storage(sid, inst), Some((true, Some(_)))));
    assert_eq!(backend.buffer_storage(sid, uniform), Some((true, None)));
    assert_eq!(hw.executed_jobs().iter().map(|j| j.job_type).collect::<Vec<_>>(),
               [JobType::Vertex, JobType::Tiler, JobType::Fragment]);
    assert_eq!(hw.r32(mmu::MMU_IRQ_RAWSTAT), 0);
    assert_eq!((pixels.w, pixels.h), (W, H));
    assert_eq!(&pixels.rgba[..4], &[51, 128, 204, 255]);
    assert_eq!(&pixels.rgba[pixels.rgba.len() - 4..], &[51, 128, 204, 255]);

    // The second row starts at byte 32 and requires 64-byte-aligned instance staging.
    let mut cmd = CmdWriter::new(sid);
    draw_quad(&mut cmd, 2, 1, 1);
    backend.submit(&mut world, sid, &unsafe { cmd.buf().view().unwrap() });
    backend.window_pixels(&mut world, sid, Some(WIN)).unwrap();
    backend.step(&mut world, sid);
    let session = world.session(sid).unwrap();
    assert_eq!(session.last_frame_done, 2);
    assert_eq!((session.stats.failed_frames, session.stats.skipped_draws, session.stats.bad_args), (0, 0, 0));
    assert_eq!(hw.executed_jobs().len(), 6);
    assert_eq!(hw.r32(mmu::MMU_IRQ_RAWSTAT), 0);
}

#[test]
fn mali_triple_frame_slots_queue_three_frames_without_overflow() {
    use makepad_hal::session::World;
    let (mut backend, _hw, gate) = direct_backend(true);
    let mut world = World::new();
    let sid = world.open(1);
    assert_eq!(backend.frame_slots(), 3);
    assert_eq!(backend.next_slot(), 0);
    for frame in 1..=3 {
        let mut w = CmdWriter::new(sid);
        if frame == 1 {
            w.window_create(WIN, window_kind::NORMAL, Id::NONE, [0.0, 0.0, W as f32, H as f32], false);
        }
        clear_frame(&mut w, frame);
        backend.submit(&mut world, sid, &unsafe { w.buf().view().unwrap() });
        if frame == 1 { gate.entered.recv_timeout(WAIT).expect("first JS0"); }
        assert_eq!(backend.next_slot(), frame as usize % 3);
        assert!(!backend.queue_reported_full());
    }
    assert_eq!(world.session(sid).unwrap().last_frame_done, 0);
    gate.release.send(()).unwrap();
    backend.window_pixels(&mut world, sid, Some(WIN)).unwrap();
    backend.step(&mut world, sid);
    let mut store = EventStore::new(sid, 64, 4096);
    let mut buf = store.buf();
    let count = world.session_mut(sid).unwrap().events.drain_into(&mut buf);
    let frames: Vec<_> = store.reader(count, buf.arena_len).filter_map(|(_, e)| match e {
        HalEvent::FrameDone { frame, .. } => Some(frame),
        _ => None,
    }).collect();
    assert_eq!(frames, [1, 2, 3]);
}

#[test]
fn warmed_quad_packet_and_gpu_descriptors_allocate_nothing() {
    use makepad_hal::{exec::Gpu, session::World};

    let (hw, alloc) = MockMaliHw::new(16 << 20);
    let clock = FakeClock::default();
    let mut dev = MaliDevice::init(PausableGpu { hw, stuck: Default::default(), pause: Mutex::new(None) }, &clock, alloc).unwrap();
    let fb = FbTarget {
        buf: dev.alloc.alloc_gpu((W * H * 4) as usize, PAGE_SIZE).unwrap(),
        width: W,
        height: H,
        stride_bytes: W * 4,
        format: ColorTargetFormat::Bgra8888Linear,
        owned: true,
    };
    let (tx, rx) = mpsc::sync_channel(1);
    let mut backend = MaliBackend::from_device_with_handoff(
        dev,
        clock,
        hal_mali::NoInput,
        fb,
        |b| VopPresenter::new(Panel::default(), b),
        Some(Arc::new(move |_, _| {
            let _ = tx.send(ALLOCS.get());
        })),
        None,
        Arc::new(BootHandoff::new()),
    )
    .unwrap();
    let mut world = World::new();
    let sid = world.open(1);
    let cmds = quad_commands(sid, &compile_midgard_quad(None));
    let buf = cmds.buf();
    // SAFETY: cmds owns every slice throughout the test.
    let view = unsafe { buf.view() }.unwrap();
    backend.submit(&mut world, sid, &view);
    let mut previous_worker = rx.recv_timeout(WAIT).unwrap();
    for frame in 2..=8 {
        backend.step(&mut world, sid);
        let session = world.session_mut(sid).unwrap();
        let before = ALLOCS.get();
        let submitted = backend.frame(session, sid, WIN, target::WINDOW, 0, &view, 0).unwrap();
        let host_allocs = ALLOCS.get() - before;
        assert!(submitted.window && submitted.deps.is_empty());
        let worker = rx.recv_timeout(WAIT).unwrap();
        if frame > 3 {
            assert_eq!(host_allocs, 0, "warmed packet and in-place uniform packing");
            assert_eq!(worker - previous_worker, 0, "warmed GPU descriptors and worker FIFO");
        }
        previous_worker = worker;
    }
}

#[test]
fn reopened_session_discards_previous_incarnations_readback_and_presentation() {
    let rig = Rig::new(false, None);
    let req = OpenReq { backend: backend_id::MALI, dpi_hint: 1.0, ..Default::default() };
    let sid = rig.hal.open_host(&req).session;
    let mut w = CmdWriter::new(sid);
    w.window_create(WIN, window_kind::NORMAL, Id::NONE, [0.0, 0.0, W as f32, H as f32], false);
    clear_frame(&mut w, 42);
    w.snapshot(WIN, 123);
    rig.hal.submit(&w.buf());
    // Completes the copy on the worker, leaving its event in the mailbox.
    assert!(rig.hal.window_pixels(sid, Some(WIN)).is_some());
    assert_eq!(rig.hal.open_host(&req).session, sid);
    rig.panel.0.store(true, Ordering::Release);
    let mut next = CmdWriter::new(sid);
    clear_frame(&mut next, 1);
    rig.hal.submit(&next.buf());
    assert!(rig.hal.window_pixels(sid, Some(WIN)).is_some());
    let mut events = EventStore::new(sid, 128, 4096);
    let mut buf = events.buf();
    let n = rig.hal.pump(0, &mut buf);
    for (_, e) in events.reader(n, buf.arena_len) {
        assert!(
            !matches!(e, HalEvent::Readback { req: 123, .. } | HalEvent::FrameDone { frame: 42, .. }),
            "old GPU completion reached the reopened session"
        );
    }
    rig.hal.with_world(|w| {
        let session = w.session(sid).unwrap();
        assert_eq!(session.last_frame_done, 1);
        assert_eq!(session.stats.window_frames, 0, "old VOP latch reached the reopened session");
    });
}

#[test]
fn hung_gpu_refuses_queued_work_and_keeps_dma_storage() {
    let rig = Rig::new(true, None);
    let pa = rig.begin_texture_frame();
    let mut w = CmdWriter::new(rig.info.session);
    w.texture_destroy(TEX);
    clear_frame(&mut w, 2);
    rig.hal.submit(&w.buf());
    rig.stuck.store(true, Ordering::Release);
    rig.gate.release.send(()).unwrap();
    rig.until(|e| matches!(e, HalEvent::FrameDone { frame: 2, .. }));
    rig.stuck.store(false, Ordering::Release); // A reset never authorizes fresh submits on this device.
    let mut later = CmdWriter::new(rig.info.session);
    clear_frame(&mut later, 3);
    rig.hal.submit(&later.buf());
    assert!(rig.hal.window_pixels(rig.info.session, None).is_none());
    rig.hal.close(rig.info.session);
    rig.hal.before_exit();
    assert!(rig.hw.executed_jobs().is_empty(), "queued work ran after the reset");
    assert!(!rig.freed.lock().unwrap().contains(&pa), "unconfirmed DMA storage was freed");
}

fn clear_frame_color(w: &mut CmdWriter, frame: u64, rgba: [f32; 4]) {
    w.frame_begin(frame, FrameMeta::default());
    let mut load = [pass_load::DONT_CARE; 5];
    load[0] = pass_load::CLEAR;
    w.pass(Pass {
        kind: pass_kind::DRAW,
        color: [Id::NONE; 4],
        depth: Id::NONE,
        load,
        clear: [rgba; 4],
        samples: 1,
        dpi: 1.0,
        ..Default::default()
    });
    w.frame_end(WIN, target::WINDOW);
}

fn pump_sid_until(hal: &Hal, sid: u32, mut visit: impl FnMut(HalEvent<'_>) -> bool) {
    let deadline = Instant::now() + WAIT;
    let mut done = false;
    while !done {
        let remaining = deadline.saturating_duration_since(Instant::now());
        assert!(!remaining.is_zero(), "timed out waiting for HAL event on session {sid}");
        let mut store = EventStore::new(sid, 128, 4096);
        let mut buf = store.buf();
        let n = hal.pump(remaining.as_nanos() as u64, &mut buf);
        for (_, ev) in store.reader(n, buf.arena_len) {
            done |= visit(ev);
        }
    }
}

fn submit_offscreen_first_frame(rig: &Rig, sid: u32) {
    let mut wa = CmdWriter::new(sid);
    wa.window_create(WIN, window_kind::NORMAL, Id::NONE, [0.0, 0.0, W as f32, H as f32], false);
    wa.texture_create(TEX, usage::RENDER_TARGET | usage::SAMPLED, format::BGRA8, 4, 4, [1, 1], Attr::default());
    wa.frame_begin(1, FrameMeta::default());
    let mut load = [pass_load::DONT_CARE; 5];
    load[0] = pass_load::CLEAR;
    wa.pass(Pass {
        kind: pass_kind::DRAW,
        color: [TEX, Id::NONE, Id::NONE, Id::NONE],
        depth: Id::NONE,
        load,
        clear: [[0.5, 0.5, 0.5, 1.0]; 4],
        samples: 1,
        dpi: 1.0,
        ..Default::default()
    });
    wa.frame_end(WIN, target::WINDOW);
    rig.hal.submit(&wa.buf());
    pump_sid_until(&rig.hal, sid, |e| matches!(e, HalEvent::FrameDone { frame: 1, .. }));
}

#[test]
fn boot_splash_atomic_handoff_suppresses_late_boot_flips_and_preserves_app_on_boot_close() {
    static HANDOFF_CALLS: AtomicU32 = AtomicU32::new(0);
    static HANDOFF_TS: AtomicU64 = AtomicU64::new(0);
    fn on_handoff(ts: u64) {
        HANDOFF_TS.store(ts, Ordering::Release);
        HANDOFF_CALLS.fetch_add(1, Ordering::AcqRel);
    }

    HANDOFF_CALLS.store(0, Ordering::Release);
    HANDOFF_TS.store(0, Ordering::Release);
    hal_mali::clear_app_first_frame_callback();
    hal_mali::set_boot_splash_session(0);

    let rig = Rig::new_global(false, None);
    let boot_sid = rig.info.session;
    hal_mali::set_boot_splash_session(boot_sid);
    hal_mali::on_app_first_frame_callback(on_handoff);
    assert_eq!(hal_mali::boot_splash_session(), boot_sid);
    assert_eq!(hal_mali::display_owner_session(), boot_sid);

    // 1. Boot session renders its blue Galaxy frame #1 and latches on VOP.
    let mut wb = rig.window();
    clear_frame_color(&mut wb, 1, [0.0, 0.0, 1.0, 1.0]);
    rig.hal.submit(&wb.buf());
    pump_sid_until(&rig.hal, boot_sid, |e| matches!(e, HalEvent::FrameDone { frame: 1, .. }));
    rig.panel.0.store(true, Ordering::Release);
    let px_boot = rig.hal.window_pixels(boot_sid, None).expect("boot window pixels");
    assert_eq!(&px_boot.rgba[0..4], &[0, 0, 255, 255]);
    assert_eq!(HANDOFF_CALLS.load(Ordering::Acquire), 0);

    // 2. App session opens: must NOT steal display_owner or fire handoff callback.
    let app_info = rig.hal.open(&OpenReq {
        backend: backend_id::MALI,
        app_key: 0xD50_A99,
        dpi_hint: 1.0,
        ..Default::default()
    });
    let app_sid = app_info.session;
    assert_ne!(app_sid, boot_sid);
    assert_eq!(hal_mali::boot_splash_session(), boot_sid);
    assert_eq!(hal_mali::display_owner_session(), boot_sid);
    assert_eq!(HANDOFF_CALLS.load(Ordering::Acquire), 0);

    // 3. App offscreen-only frame (warming render target): must NOT steal display_owner.
    submit_offscreen_first_frame(&rig, app_sid);
    assert_eq!(hal_mali::boot_splash_session(), boot_sid, "offscreen pass must not clear boot_session");
    assert_eq!(hal_mali::display_owner_session(), boot_sid, "offscreen pass must not steal display_owner");
    assert_eq!(HANDOFF_CALLS.load(Ordering::Acquire), 0);

    // 4. App renders its first window frame (green): atomic flip + ownership handoff + callback!
    let mut wa_first = CmdWriter::new(app_sid);
    clear_frame_color(&mut wa_first, 2, [0.0, 1.0, 0.0, 1.0]);
    rig.hal.submit(&wa_first.buf());
    pump_sid_until(&rig.hal, app_sid, |e| matches!(e, HalEvent::FrameDone { frame: 2, .. }));
    assert_eq!(hal_mali::boot_splash_session(), 0, "boot_session must clear on app frame #1");
    assert_eq!(hal_mali::display_owner_session(), app_sid, "display_owner must switch atomically to app_sid");
    assert_eq!(HANDOFF_CALLS.load(Ordering::Acquire), 1, "app_first_frame callback must fire once");
    assert!(HANDOFF_TS.load(Ordering::Acquire) > 0, "handoff timestamp must be non-zero");

    let px_app1 = rig.hal.window_pixels(app_sid, None).expect("app frame #1 pixels");
    assert_eq!(&px_app1.rgba[0..4], &[0, 255, 0, 255], "app green frame must be on VOP");

    // 5. Late / in-flight boot_sid frame (red) after handoff: must retire silently without
    //    running GPU fragment jobs or overwriting app_sid's scanout, while still committing
    //    shared GPU texture uploads from app_sid!
    let jobs_before_late_boot = rig.hw.executed_jobs().len();
    let mut wa_upload = CmdWriter::new(app_sid);
    wa_upload.texture_update_owned(TEX, 0, [0, 0, 1, 1], 0, vec![0x11, 0x22, 0x33, 0xFF]);
    rig.hal.submit(&wa_upload.buf());

    let mut wb_late = CmdWriter::new(boot_sid);
    clear_frame_color(&mut wb_late, 2, [1.0, 0.0, 0.0, 1.0]);
    rig.hal.submit(&wb_late.buf());
    pump_sid_until(&rig.hal, boot_sid, |e| matches!(e, HalEvent::FrameDone { frame: 2, .. }));

    assert_eq!(
        rig.hw.executed_jobs().len(),
        jobs_before_late_boot,
        "retired boot_sid frame must not submit GPU fragment jobs"
    );
    assert_eq!(HANDOFF_CALLS.load(Ordering::Acquire), 1, "callback must never fire twice");
    let px_after_late = rig.hal.window_pixels(app_sid, None).expect("app pixels preserved after late boot frame");
    assert_eq!(&px_after_late.rgba[0..4], &[0, 255, 0, 255], "late boot frame must not overwrite app scanout");

    // Verify app_sid's texture upload carried inside the retired boot packet still took effect.
    let mut wa_read = CmdWriter::new(app_sid);
    wa_read.texture_readback(TEX, 99, [0, 0, 1, 1]);
    rig.hal.submit(&wa_read.buf());
    pump_sid_until(&rig.hal, app_sid, |e| match e {
        HalEvent::Readback { req: 99, status, lease, .. } => {
            assert_eq!(status, readback::OK);
            // SAFETY: sole consumer of this readback lease.
            let bytes = unsafe { makepad_hal::lease::Held::from_payload(lease) }.unwrap();
            assert_eq!(&*bytes, &[0x33, 0x22, 0x11, 0xFF], "BGRA->RGBA upload committed across retired boot frame");
            true
        }
        _ => false,
    });

    // 6. Closing boot_sid leaves app_sid and display_owner intact, and routes touch to app_sid.
    assert!(rig.hal.close(boot_sid));
    assert_eq!(hal_mali::display_owner_session(), app_sid, "closing boot_sid must not clear app display_owner");
    rig.panel.0.store(true, Ordering::Release);

    let mut wa_next = CmdWriter::new(app_sid);
    clear_frame_color(&mut wa_next, 3, [1.0, 1.0, 0.0, 1.0]);
    rig.hal.submit(&wa_next.buf());
    pump_sid_until(&rig.hal, app_sid, |e| matches!(e, HalEvent::FrameDone { frame: 3, .. }));
    let px_app2 = rig.hal.window_pixels(app_sid, None).expect("app frame #2 pixels");
    assert_eq!(&px_app2.rgba[0..4], &[255, 255, 0, 255]);

    {
        let mut q = rig.input.lock().unwrap();
        q.push_back(VirtioInputEvent::new(EV_KEY, BTN_TOUCH, 1));
        q.push_back(VirtioInputEvent::new(EV_ABS, ABS_X, 40));
        q.push_back(VirtioInputEvent::new(EV_ABS, ABS_Y, 20));
        q.push_back(VirtioInputEvent::new(EV_SYN, SYN_REPORT, 0));
    }
    pump_sid_until(&rig.hal, app_sid, |e| {
        matches!(e, HalEvent::MouseDown { x, y, button: 1, .. } if x == 40.0 && y == 20.0)
    });

    // 7. Closing app_sid clears display_owner cleanly.
    assert!(rig.hal.close(app_sid));
    assert_eq!(hal_mali::display_owner_session(), 0);
    hal_mali::clear_app_first_frame_callback();
    rig.hal.before_exit();
}

#[test]
fn direct_fb_first_frame_callback_fires_once_without_boot_session() {
    static COUNT: AtomicU32 = AtomicU32::new(0);
    static TIMESTAMP: AtomicU64 = AtomicU64::new(0);
    fn first_frame(ns: u64) {
        TIMESTAMP.store(ns, Ordering::Release);
        COUNT.fetch_add(1, Ordering::AcqRel);
    }

    let handoff = Arc::new(BootHandoff::new());
    handoff.set_boot_splash_session(0);
    handoff.set_app_first_frame_callback(first_frame);
    let rig = Rig::new_inner(false, None, Some(handoff));
    let sid = rig.info.session;
    let splash = vec![0x5a; (W * H * 4) as usize];
    let ram = rig.hw.ram();
    assert!(ram.lock().unwrap().write_pa(rig.boot_fb_pa, &splash));
    submit_offscreen_first_frame(&rig, sid);
    assert_eq!(COUNT.load(Ordering::Acquire), 0);
    for frame in [2, 3] {
        let mut cmds = CmdWriter::new(sid);
        clear_frame_color(&mut cmds, frame, [0.0, 1.0, 0.0, 1.0]);
        rig.hal.submit(&cmds.buf());
        pump_sid_until(&rig.hal, sid, |ev| matches!(ev, HalEvent::FrameDone { frame: n, .. } if n == frame));
        assert_eq!(COUNT.load(Ordering::Acquire), 1);
        assert!(TIMESTAMP.load(Ordering::Acquire) > 0);
        if frame == 2 {
            let mut scanned = vec![0; splash.len()];
            assert!(ram.lock().unwrap().read_pa(rig.boot_fb_pa, &mut scanned));
            assert_eq!(scanned, splash, "first window render must preserve the boot framebuffer");
        }
        rig.panel.0.store(true, Ordering::Release);
    }
    assert!(rig.hal.close(sid));
    rig.hal.before_exit();
}
