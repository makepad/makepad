//! Host integration tests for `os/relax_host/src/hal_mali.rs`, driving the real
//! `MaliBackend` on `makepad_os_mali::mock::MockMaliHw` with a compiled `MKPMAL1` `DrawQuad`
//! shader, `CmdWriter` `FramePacket`, and live FT5422 touch input events.
//!
//! Run with:
//! `RUSTFLAGS="--cfg makepad_os" cargo test --manifest-path os/platforms/rk3399/mali_midgard/Cargo.toml --test hal_mali`
#![cfg(makepad_os)]

extern crate alloc;

#[allow(dead_code)]
#[path = "../../../../relax_host/src/hal_mali.rs"]
mod hal_mali;
#[allow(dead_code)]
#[path = "../../../../relax_host/src/wm_scanout.rs"]
mod wm_scanout;

use std::collections::VecDeque;
use std::sync::{mpsc, Arc, Mutex};
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, AtomicUsize, Ordering};
use std::time::{Duration, Instant};

use dho900_input::ft5422::{
    ABS_MT_POSITION_X, ABS_MT_POSITION_Y, ABS_MT_SLOT, ABS_MT_TRACKING_ID, ABS_X, ABS_Y,
    BTN_TOUCH, SYN_REPORT,
};
use hal_mali::{BootHandoff, FbTarget, InputPoller, MaliBackend, RemoteInput, VopPresenter};
use makepad_hal::buffers::{CmdWriter, EventStore};
use makepad_hal::direct::DisplayInventory;
use makepad_hal::events::HalEvent;
use makepad_hal::types::*;
use makepad_hal::{Backend, BackendCtx, Caps, Hal};
use makepad_os_core::abi::{VirtioInputEvent, EV_ABS, EV_KEY, EV_SYN};
use makepad_os_mali::desc::{ColorTargetFormat, JobType};
use makepad_os_mali::jm::MaliDevice;
use makepad_os_mali::mmu::PAGE_SIZE;
use makepad_os_mali::mock::{FakeClock, MockMaliHw};
use makepad_os_core::drv::Mmio;
use makepad_os_mali::mock::MockGpuAlloc;
use makepad_os_mali::regs::job;
use makepad_os_mali::{GpuAlloc, GpuBuf};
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

fn compile_midgard_quad() -> Vec<u8> {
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
    let raw = MaliDrawBinary::compile_dialect(&output, &mut ir, &vm).expect("MKPMAL1 compile");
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

/// Only the test can raise FS. A real swapchain and its W1C logic run on the worker, whose
/// allocations so far each access notes.
#[derive(Clone, Default)]
struct Panel(Arc<AtomicBool>, Arc<AtomicUsize>);
impl Mmio for Panel {
    fn r32(&self, off: u32) -> u32 {
        self.1.store(ALLOCS.get(), Ordering::Release);
        if off == reg::INTR_RAW_STATUS0 && self.0.load(Ordering::Acquire) {
            bits::INTR_FS
        } else {
            0
        }
    }
    fn w32(&self, off: u32, v: u32) {
        self.1.store(ALLOCS.get(), Ordering::Release);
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
    /// The worker's thread dies when it leaves the pause.
    dies: Arc<AtomicBool>,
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
                assert!(!self.dies.load(Ordering::Acquire), "the test ends this worker");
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
        if let Some((entered, release)) = SLOW_COPY.take() {
            entered.send(()).unwrap();
            release.recv_timeout(WAIT).expect("the copy goes on");
        }
        self.alloc.write_buf(buf, off, src);
    }
}

thread_local! {
    /// The thread's next copy into GPU memory says that it began and waits.
    static SLOW_COPY: Cell<Option<(mpsc::Sender<()>, mpsc::Receiver<()>)>> = const { Cell::new(None) };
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
    dies: Arc<AtomicBool>,
    /// Where the backend publishes desktop frames and takes viewer input from.
    links: (&'static wm_scanout::DesktopScanout, &'static RemoteInput),
}

impl Rig {
    fn new(paused: bool) -> Self {
        Self::new_inner(paused, Some(Arc::new(BootHandoff::new())))
    }

    fn new_global(paused: bool) -> Self {
        Self::new_inner(paused, None)
    }

    fn new_inner(paused: bool, handoff: Option<Arc<BootHandoff>>) -> Self {
        Self::open(paused, handoff, false)
    }

    /// A launched WM gets the desktop head.
    fn with_desktop(paused: bool) -> Self {
        Self::open(paused, Some(Arc::new(BootHandoff::new())), true)
    }

    fn open(paused: bool, handoff: Option<Arc<BootHandoff>>, desktop: bool) -> Self {
        let (hw, alloc) = MockMaliHw::new(16 * 1024 * 1024);
        let input = Arc::new(Mutex::new(VecDeque::new()));
        let input_q = input.clone();
        let panel = Panel::default();
        let vop = panel.clone();
        let freed = Arc::new(Mutex::new(Vec::new()));
        let (entered_tx, entered) = mpsc::channel();
        let (release, release_rx) = mpsc::channel();
        let stuck = Arc::new(AtomicBool::new(false));
        let dies = Arc::new(AtomicBool::new(false));
        let mmio = PausableGpu { hw: hw.clone(), stuck: stuck.clone(), dies: dies.clone(), pause: Mutex::new(paused.then_some((entered_tx, release_rx))) };
        let alloc = TrackingAlloc { alloc, freed: freed.clone() };
        let boot_fb_pa = Arc::new(AtomicU64::new(0));
        let boot_fb = boot_fb_pa.clone();
        let setup = Mutex::new(Some((mmio, alloc)));
        let links = Arc::new(Mutex::new(None));
        let links_out = links.clone();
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
                        h.clone(),
                    )?,
                    None => MaliBackend::from_device(
                        dev,
                        clock,
                        QueueInput(input_q.clone()),
                        fb,
                        |bus| VopPresenter::new(vop.clone(), bus),
                        Some(ctx.sessions.clone()),
                    )?,
                };
                let backend = if desktop { backend.with_desktop_head(|| true) } else { backend };
                *links_out.lock().unwrap() = Some((backend.desktop_scanout(), backend.remote_input()));
                Ok(Box::new(backend) as Box<dyn Backend>)
            }),
        );
        let info =
            hal.open(&OpenReq { backend: backend_id::AUTO, app_key: 0xD50, dpi_hint: 1.0, ..Default::default() });
        assert_eq!(info.backend, backend_id::MALI);
        let links = links.lock().unwrap().take().expect("the backend opened");
        Self { boot_fb_pa: boot_fb_pa.load(Ordering::Acquire), hal, info, input, hw, panel, freed, stuck, dies, gate: JobGate { entered, release }, links }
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
    draw_quad(&mut cw, 1, 0, 2, pass_load::CLEAR);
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

fn draw_quad(cw: &mut CmdWriter, frame: u64, first: u32, count: u32, color_load: u8) {
    let (w, h) = (W, H);
    let mut pass_uni_f32 = Vec::new();
    pass_uni_f32.extend_from_slice(&identity_mat4());
    pass_uni_f32.extend_from_slice(&identity_mat4());
    pass_uni_f32.extend_from_slice(&[1.0, 0.5, 0.0, 0.0]);
    let pass_uni_bytes = f32_bytes(&pass_uni_f32);

    cw.frame_begin(frame, FrameMeta::default());
    let pass_u = cw.put_uniform_bytes(&pass_uni_bytes);
    let mut load = [pass_load::DONT_CARE; 5];
    load[0] = color_load;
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
    let mkpmal = compile_midgard_quad();
    let rig = Rig::new(false);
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
    let (mut saw_pipe_ready, mut saw_frame_done, mut saw_touch, mut saw_mouse) = (false, false, false, false);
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
                HalEvent::MouseDown { .. } | HalEvent::MouseMove { .. } | HalEvent::MouseUp { .. } => saw_mouse = true,
                _ => {}
            }
        }
    }

    assert!(saw_pipe_ready, "PipelineReady must fire for MKPMAL1 pipeline");
    assert!(saw_frame_done, "FrameDone must fire after Mali-T860 JS0 completion");
    assert!(saw_touch, "FT5422 touch event must reach session");
    assert!(!saw_mouse, "FT5422's single-touch emulation must not reach the session as a second (mouse) pointer");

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
    let rig = Rig::new(true);
    let pa = rig.begin_texture_frame();
    let mut w = CmdWriter::new(rig.info.session);
    w.texture_readback(TEX, 10, [2, 0, 1, 2]);
    // Two BGRA rows, each one pixel wide, in a three-pixel texture with padded stride.
    w.texture_update_owned(TEX, 0, [2, 0, 1, 2], 0, vec![1, 2, 3, 4, 5, 6, 7, 8]);
    // Wider than the texture: it reads what there is.
    w.texture_readback(TEX, 11, [2, 0, 9, 2]);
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
    let rig = Rig::new(true);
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
    let rig = Rig::new(true);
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
    compile_midgard_quad();
    let rig = Rig::new(false);
    let sid = rig.info.session;
    let mut w = rig.window();
    clear_frame(&mut w, 1);
    rig.hal.submit(&w.buf());
    rig.until(|e| matches!(e, HalEvent::FrameDone { frame: 1, .. }));
    let presented = || rig.hal.with_world(|w| w.session(sid).unwrap().stats.window_frames);
    assert_eq!(presented(), 0, "CFG_DONE alone cannot open the presentation gate");

    rig.panel.0.store(true, Ordering::Release);
    let deadline = Instant::now() + WAIT;
    while presented() == 0 {
        let remaining = deadline.saturating_duration_since(Instant::now());
        assert!(!remaining.is_zero(), "worker missed idle frame-start");
        rig.pump(remaining, |_| {});
    }
    assert_eq!(presented(), 1);
    rig.hal.before_exit();
}

fn direct_backend(paused: bool) -> (MaliBackend<MockGpuAlloc, hal_mali::NoInput>, MockMaliHw, JobGate) {
    let (hw, alloc) = MockMaliHw::new(16 << 20);
    let (entered_tx, entered) = mpsc::channel();
    let (release, release_rx) = mpsc::channel();
    let gpu = PausableGpu {
        hw: hw.clone(), stuck: Default::default(), dies: Default::default(),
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
        |b| VopPresenter::new(Panel::default(), b), None, Arc::new(BootHandoff::new())).unwrap();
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
    let mut cmd = quad_resources(sid, &compile_midgard_quad());
    let patch = f32_bytes(&[0.75]);
    cmd.buffer_update_owned(vb, 8, patch);
    cmd.buffer_create(uniform, buffer_kind::UNIFORM, 16, Attr::default());
    draw_quad(&mut cmd, 1, 0, 2, pass_load::CLEAR);
    // SAFETY: cmd owns the payloads until submit returns.
    backend.submit(&mut world, sid, &unsafe { cmd.buf().view().unwrap() });
    let pixels = backend.begin_window_read(&mut world, sid, Some(WIN)).unwrap().wait(WAIT).unwrap();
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
    draw_quad(&mut cmd, 2, 1, 1, pass_load::CLEAR);
    backend.submit(&mut world, sid, &unsafe { cmd.buf().view().unwrap() });
    backend.begin_window_read(&mut world, sid, Some(WIN)).unwrap().wait(WAIT).unwrap();
    backend.step(&mut world, sid);
    let session = world.session(sid).unwrap();
    assert_eq!(session.last_frame_done, 2);
    assert_eq!((session.stats.failed_frames, session.stats.skipped_draws, session.stats.bad_args), (0, 0, 0));
    assert_eq!(hw.executed_jobs().len(), 6);
    assert_eq!(hw.r32(mmu::MMU_IRQ_RAWSTAT), 0);

    // A draw without its instances is dropped and counted.
    let skipped = hal_mali::stats().skipped_draws;
    let mut cmd = CmdWriter::new(sid);
    cmd.buffer_destroy(inst);
    draw_quad(&mut cmd, 3, 0, 1, pass_load::CLEAR);
    // SAFETY: cmd owns the payloads until submit returns.
    backend.submit(&mut world, sid, &unsafe { cmd.buf().view().unwrap() });
    assert_eq!(world.session(sid).unwrap().stats.skipped_draws, 1);
    assert!(hal_mali::stats().skipped_draws > skipped);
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
    backend.begin_window_read(&mut world, sid, Some(WIN)).unwrap().wait(WAIT).unwrap();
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
    let mut dev = MaliDevice::init(PausableGpu { hw, stuck: Default::default(), dies: Default::default(), pause: Mutex::new(None) }, &clock, alloc).unwrap();
    let fb = FbTarget {
        buf: dev.alloc.alloc_gpu((W * H * 4) as usize, PAGE_SIZE).unwrap(),
        width: W,
        height: H,
        stride_bytes: W * 4,
        format: ColorTargetFormat::Bgra8888Linear,
        owned: true,
    };
    let panel = Panel::default();
    let vop = panel.clone();
    let mut backend = MaliBackend::from_device_with_handoff(
        dev,
        clock,
        hal_mali::NoInput,
        fb,
        |b| VopPresenter::new(vop, b),
        None,
        Arc::new(BootHandoff::new()),
    )
    .unwrap();
    let mut world = World::new();
    let sid = world.open(1);
    let cmds = quad_commands(sid, &compile_midgard_quad());
    let buf = cmds.buf();
    // SAFETY: cmds owns every slice throughout the test.
    let view = unsafe { buf.view() }.unwrap();
    backend.submit(&mut world, sid, &view);
    // the worker's allocations once it presented the next frame (every one is numbered as `view`)
    let worker_allocs = |backend: &mut MaliBackend<_, _>, world: &mut World, frame: u64| {
        let started = Instant::now();
        let mut done = 0;
        while done == 0 {
            assert!(started.elapsed() < WAIT, "frame {frame} did not finish");
            backend.step(world, sid);
            world.session_mut(sid).unwrap().events.drain_with(|e, _| done += (e.tag == makepad_hal::events::event_tag::FrameDone) as u32);
            std::thread::yield_now();
        }
        panel.1.load(Ordering::Acquire)
    };
    let mut previous_worker = worker_allocs(&mut backend, &mut world, 1);
    for frame in 2..=8 {
        backend.step(&mut world, sid);
        let session = world.session_mut(sid).unwrap();
        let before = ALLOCS.get();
        let submitted = backend.frame(session, sid, WIN, target::WINDOW, 0, &view, 0).unwrap();
        let host_allocs = ALLOCS.get() - before;
        assert!(submitted.window && submitted.deps.is_empty());
        let worker = worker_allocs(&mut backend, &mut world, frame);
        if frame > 3 {
            assert_eq!(host_allocs, 0, "warmed packet and in-place uniform packing");
            assert_eq!(worker - previous_worker, 0, "warmed GPU descriptors and worker FIFO");
        }
        previous_worker = worker;
    }
}

#[test]
fn reopened_session_discards_previous_incarnations_readback_and_presentation() {
    let rig = Rig::new(false);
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
    let rig = Rig::new(true);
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

#[test]
fn a_pipeline_create_never_delays_another_sessions_batch() {
    let rig = Rig::new(false);
    let (hal, code) = (&rig.hal, compile_midgard_quad());
    let other = hal.open(&OpenReq { backend: backend_id::MALI, app_key: 0x51, ..Default::default() }).session;
    assert_ne!(other, 0);
    let creates_while = |sid: u32, during: &dyn Fn()| std::thread::scope(|scope| {
        let ((entered, began), (go, release)) = (mpsc::channel(), mpsc::channel());
        let code = &code;
        let creating = scope.spawn(move || {
            SLOW_COPY.set(Some((entered, release)));
            hal.submit(&quad_resources(sid, code).buf());
        });
        began.recv_timeout(WAIT).expect("the shader copy");
        during();
        go.send(()).unwrap();
        creating.join().unwrap();
    });
    creates_while(rig.info.session, &|| {
        let mut w = CmdWriter::new(other);
        w.query_reply(7, b"ran");
        hal.submit(&w.buf());
        assert!(hal.with_world(|w| w.session(other).unwrap().replies.iter().any(|r| r.0 == 7)));
    });
    rig.until(|e| matches!(e, HalEvent::PipelineReady { .. }));
    // the session ends while its shaders are copied: their memory goes with it
    let freed = rig.freed.lock().unwrap().len();
    creates_while(other, &|| assert!(hal.close(other)));
    assert_eq!(rig.freed.lock().unwrap().len(), freed + 2);
}

#[test]
fn a_dying_worker_ends_a_drain_and_fails_its_reads() {
    let rig = Rig::new(true);
    let sid = rig.info.session;
    let pa = rig.begin_texture_frame();
    let mut w = CmdWriter::new(sid);
    w.texture_destroy(TEX);
    clear_frame(&mut w, 2);
    rig.hal.submit(&w.buf());
    let completion = rig.hal.frame_completion(sid).expect("a completion");
    rig.dies.store(true, Ordering::Release);
    rig.gate.release.send(()).unwrap();
    assert!(matches!(completion.wait(WAIT), Some(Err(_))), "who waits for the queue hears that it ended");
    rig.until(|e| matches!(e, HalEvent::FrameDone { frame: 2, .. }));
    let asked = Instant::now();
    assert!(rig.hal.window_pixels(sid, None).is_none());
    rig.hal.close(sid);
    rig.hal.before_exit();
    assert!(asked.elapsed() < WAIT, "nobody waits for a thread that is gone");
    assert!(!rig.freed.lock().unwrap().contains(&pa), "storage of a job nobody saw end was freed");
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

#[test]
fn offscreen_work_does_not_stop_the_panel_clock() {
    let rig = Rig::new(true);
    let hal = &rig.hal;
    hal.clock_set(0);
    let visible = rig.window();
    hal.submit(&visible.buf());
    rig.pump(Duration::ZERO, |_| {});
    let sid = hal.open_domain(&OpenReq { backend: backend_id::AUTO, parent: rig.info.session,
        ..Default::default() }, Default::default()).session;
    assert_ne!(sid, 0);
    let mut hidden = CmdWriter::new(sid);
    hidden.window_create(WIN, window_kind::NORMAL, Id::NONE, [0., 0., 32., 16.], false);
    clear_frame(&mut hidden, 1);
    hal.submit(&hidden.buf());
    rig.gate.entered.recv_timeout(WAIT).expect("hidden frame reached JS0");
    let mut ask = CmdWriter::new(rig.info.session);
    ask.frame_request(WIN);
    hal.submit(&ask.buf());
    hal.clock_advance(1_000_000_000);
    let mut ready = false;
    rig.pump(Duration::ZERO, |e| ready |= matches!(e, HalEvent::FrameReady { window: WIN, .. }));
    rig.gate.release.send(()).unwrap();
    assert!(ready, "desktop beat withheld until the hidden GPU packet finished");
}

#[test]
fn hidden_domain_grabs_its_own_completed_window_and_leaves_panel_and_input_alone() {
    let rig = Rig::new(false);
    let hal = &rig.hal;
    let desktop = rig.info.session;
    let mut visible = rig.window();
    clear_frame_color(&mut visible, 1, [0., 0., 1., 1.]);
    hal.submit(&visible.buf());
    rig.until(|e| matches!(e, HalEvent::FrameDone { frame: 1, .. }));
    rig.panel.0.store(true, Ordering::Release);
    let guard = makepad_hal::session::HiddenSession::new(hal);
    let parent = guard.id();
    let launch = hal.with_world(|w| w.start_domain(parent, 1, "app".into(), String::new()));
    let info = hal.open(&OpenReq { backend: backend_id::AUTO, parent, app_key: launch.app_key, ..Default::default() });
    let sid = info.session;
    assert_eq!(info.backend, backend_id::MALI);
    assert_eq!(sid, launch.domain);
    assert_eq!(info.flags & (info_flags::EMBEDDED | info_flags::DIRECT_DISPLAY), info_flags::EMBEDDED);
    let mut hidden = CmdWriter::new(sid);
    hidden.window_create(WIN, window_kind::NORMAL, Id::NONE, [0., 0., 32., 16.], false);
    clear_frame(&mut hidden, 1);
    hal.submit(&hidden.buf());
    // Auxiliary workers open without a parent even when their owner is hidden.
    let aux = hal.open(&OpenReq { backend: backend_id::AUTO, flags: open_flags::AUXILIARY, ..Default::default() });
    assert_eq!(aux.backend, backend_id::MALI);
    rig.input.lock().unwrap().push_back(VirtioInputEvent::new(EV_KEY, 30, 1));
    let mut events = EventStore::new(aux.session, 16, 1024);
    hal.pump(0, &mut events.buf());
    assert_eq!(rig.input.lock().unwrap().len(), 1);
    pump_sid_until(hal, sid, |ev| {
        assert!(!matches!(ev, HalEvent::KeyDown { .. }));
        matches!(ev, HalEvent::FrameDone { frame: 1, .. })
    });
    assert_eq!(rig.input.lock().unwrap().len(), 1);
    assert_eq!(hal.with_world(|w| w.session(sid).unwrap().stats.window_frames), 0);
    rig.until(|e| matches!(e, HalEvent::KeyDown { key: 30, .. }));
    assert!(hal.close(aux.session));
    let pixels = hal.window_pixels_timeout(sid, Some(WIN), WAIT).unwrap();
    assert_eq!((pixels.w, pixels.h, pixels.rgba.len()), (32, 16, 32 * 16 * 4));
    assert!(pixels.rgba.chunks_exact(4).all(|px| px == [255, 0, 0, 255]));
    assert!(hal.window_pixels_timeout(sid, Some(Id::new(0, 2)), WAIT).is_none());
    let visible = hal.window_pixels_timeout(desktop, Some(WIN), WAIT).unwrap();
    assert_eq!(&visible.rgba[..4], &[0, 0, 255, 255]);
    assert!(visible.rgba.chunks_exact(4).all(|px| px == [0, 0, 255, 255]));
    drop(guard);
    assert!(hal.with_world(|w| w.session(parent).is_none()));
    assert!(hal.window_pixels_timeout(sid, Some(WIN), WAIT).is_none());
    assert!(hal.with_world(|w| w.session(desktop).is_some() && w.session(sid).is_none()));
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

    let rig = Rig::new_global(false);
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
fn visible_handoff_never_loads_another_domains_scanout() {
    use JobType::{Fragment, Tiler, Vertex};
    let handoff = Arc::new(BootHandoff::new());
    let rig = Rig::new_inner(false, Some(handoff.clone()));
    handoff.set_boot_splash_session(rig.info.session);
    let open = |app_key| {
        let req = OpenReq { backend: backend_id::MALI, app_key, dpi_hint: 1.0, ..Default::default() };
        rig.hal.open_domain(&req, Default::default()).session
    };
    let shader = compile_midgard_quad();
    let draw = |sid, frame, load, expected: &[JobType]| {
        let mut w = if frame == 1 { quad_resources(sid, &shader) } else { CmdWriter::new(sid) };
        draw_quad(&mut w, frame, 0, 2, load);
        let start = rig.hw.executed_jobs().len();
        rig.hal.submit(&w.buf());
        pump_sid_until(&rig.hal, sid, |e| matches!(e, HalEvent::FrameDone { frame: n, .. } if n == frame));
        rig.panel.0.store(true, Ordering::Release);
        let jobs = rig.hw.executed_jobs();
        assert_eq!(jobs[start..].iter().map(|j| j.job_type).collect::<Vec<_>>(), expected);
        let px = rig.hal.window_pixels(sid, Some(WIN)).expect("committed frame");
        assert_eq!(px.rgba.len(), (W * H * 4) as usize);
        px.rgba
    };

    // The mock writes clears and records shader jobs without rasterizing geometry.
    // Seed every slot, then check both the clear and the absence of a reload quad.
    let user_quad = &[Vertex, Tiler, Fragment];
    let app = open(0xD50_A1);
    for frame in 1..=3 {
        let px = draw(app, frame, pass_load::CLEAR, user_quad);
        assert!(px.chunks_exact(4).all(|p| p == [51, 128, 204, 255]));
    }
    let lease = open(0xD50_B1);
    let px = draw(lease, 1, pass_load::LOAD, user_quad);
    assert_eq!((handoff.display_owner(), handoff.covered()), (lease, app));
    assert!(px.iter().all(|&b| b == 0));
    let px = draw(lease, 2, pass_load::DONT_CARE, user_quad);
    assert!(px.iter().all(|&b| b == 0));
    // A LOAD within the same window retains the leading reload quad.
    draw(lease, 3, pass_load::LOAD, &[Vertex, Tiler, Vertex, Tiler, Fragment]);
    draw(lease, 4, pass_load::CLEAR, user_quad);
    assert!(rig.hal.close(lease));
    assert_eq!(handoff.display_owner(), app);
    let px = draw(app, 4, pass_load::LOAD, user_quad);
    assert!(px.iter().all(|&b| b == 0));
    assert!(rig.hal.close(app));
    assert!(rig.hal.close(rig.info.session));
    rig.hal.before_exit();
}

/// A devhub lease's visible app covers the resident app on its first frame and hands the
/// display, input and a redraw back when it closes; the resident app keeps its beats while
/// covered. A hidden lease, a child of a windowless session, never takes the display.
#[test]
fn a_visible_lease_covers_the_resident_app_until_it_closes() {
    let handoff = Arc::new(BootHandoff::new());
    let rig = Rig::new_inner(false, Some(handoff.clone()));
    let boot_sid = rig.info.session;
    handoff.set_boot_splash_session(boot_sid);
    let open = |app_key, parent| {
        let req = OpenReq { backend: backend_id::MALI, app_key, dpi_hint: 1.0, parent, ..Default::default() };
        rig.hal.open_domain(&req, Default::default()).session
    };
    let show = |sid: u32, frame: u64, rgba: [f32; 4]| {
        let mut w = CmdWriter::new(sid);
        if frame == 1 {
            w.window_create(WIN, window_kind::NORMAL, Id::NONE, [0.0, 0.0, W as f32, H as f32], false);
        }
        clear_frame_color(&mut w, frame, rgba);
        rig.hal.submit(&w.buf());
        pump_sid_until(&rig.hal, sid, |e| matches!(e, HalEvent::FrameDone { frame: n, .. } if n == frame));
        rig.panel.0.store(true, Ordering::Release);
    };
    let touch = |sid: u32, x: i32| {
        {
            let mut q = rig.input.lock().unwrap();
            q.push_back(VirtioInputEvent::new(EV_KEY, BTN_TOUCH, 1));
            q.push_back(VirtioInputEvent::new(EV_ABS, ABS_X, x));
            q.push_back(VirtioInputEvent::new(EV_ABS, ABS_Y, 20));
            q.push_back(VirtioInputEvent::new(EV_SYN, SYN_REPORT, 0));
            q.push_back(VirtioInputEvent::new(EV_KEY, BTN_TOUCH, 0));
            q.push_back(VirtioInputEvent::new(EV_SYN, SYN_REPORT, 0));
        }
        pump_sid_until(&rig.hal, sid, |e| matches!(e, HalEvent::MouseDown { x: at, .. } if at == x as f64));
    };
    let pixel = |sid| rig.hal.window_pixels(sid, None).expect("presented pixels").rgba[0..4].to_vec();

    show(boot_sid, 1, [0.0, 0.0, 1.0, 1.0]);
    let app = open(0xD50_A1, 0);
    show(app, 1, [0.0, 1.0, 0.0, 1.0]);
    assert!(rig.hal.close(boot_sid));
    assert_eq!((handoff.boot_session(), handoff.display_owner()), (0, app));

    // 1. A hidden lease draws into its embedded window, never to the display.
    let hidden = rig.hal.with_world(|world| world.open_session(0, makepad_hal::session::HOST, false, 1.0));
    let child = open(0xD50_B1, hidden);
    let mut w = CmdWriter::new(child);
    w.window_create(WIN, window_kind::NORMAL, Id::NONE, [0.0, 0.0, W as f32, H as f32], false);
    rig.hal.submit(&w.buf());
    pump_sid_until(&rig.hal, child, |e| matches!(e, HalEvent::FrameReady { .. }));
    assert_eq!((handoff.display_owner(), handoff.covered()), (app, 0));
    assert!(rig.hal.close(child));
    rig.hal.close(hidden);
    touch(app, 30);

    // 2. A visible lease takes the display and input with its first frame.
    let lease = open(0xD50_C1, 0);
    show(lease, 1, [1.0, 0.0, 0.0, 1.0]);
    assert_eq!((handoff.display_owner(), handoff.covered()), (lease, app));
    assert_eq!(pixel(lease), [255, 0, 0, 255]);
    touch(lease, 40);

    // 3. The covered app's frames retire without GPU work; it gets the beats it asks for.
    let jobs = rig.hw.executed_jobs().len();
    let mut w = CmdWriter::new(app);
    clear_frame_color(&mut w, 2, [1.0, 1.0, 1.0, 1.0]);
    rig.hal.submit(&w.buf());
    pump_sid_until(&rig.hal, app, |e| matches!(e, HalEvent::FrameDone { frame: 2, .. }));
    assert_eq!(rig.hw.executed_jobs().len(), jobs, "a covered frame runs no GPU job");
    assert_eq!(pixel(lease), [255, 0, 0, 255]);
    let mut w = CmdWriter::new(app);
    w.frame_request(WIN);
    rig.hal.submit(&w.buf());
    pump_sid_until(&rig.hal, app, |e| matches!(e, HalEvent::FrameReady { .. }));

    // 4. Closing the lease gives the app the display and input back, with a redraw.
    assert!(rig.hal.close(lease));
    assert_eq!((handoff.display_owner(), handoff.covered()), (app, 0));
    pump_sid_until(&rig.hal, app, |e| matches!(e, HalEvent::Redraw { .. }));
    show(app, 3, [1.0, 1.0, 0.0, 1.0]);
    assert_eq!(pixel(app), [255, 255, 0, 255]);
    touch(app, 50);

    assert!(rig.hal.close(app));
    assert_eq!(handoff.display_owner(), 0);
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
    let rig = Rig::new_inner(false, Some(handoff));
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

/// Pumps `sid` for `span` (its events, its turns) without waiting for any one event.
fn pump_sid_for(hal: &Hal, sid: u32, span: Duration, mut visit: impl FnMut(HalEvent<'_>)) {
    let deadline = Instant::now() + span;
    loop {
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() { return }
        let mut store = EventStore::new(sid, 128, 4096);
        let mut buf = store.buf();
        let n = hal.pump(remaining.as_nanos() as u64, &mut buf);
        for (_, ev) in store.reader(n, buf.arena_len) {
            visit(ev);
        }
    }
}

fn output_names(inventory: &[u8]) -> Vec<String> {
    DisplayInventory::read(inventory).expect("a display inventory").snapshot.outputs.into_iter().map(|o| o.name).collect()
}

/// A root domain as the domain host opens the WM: privileged, beside the boot app.
fn open_root(rig: &Rig, app_key: u64, parent: u32, privileged: bool) -> HalInfo {
    let req = OpenReq { backend: backend_id::MALI, app_key, dpi_hint: 1.0, parent, ..Default::default() };
    rig.hal.open_domain(&req, Caps { privileged })
}

/// Opens the WM's window; answers once it is placed full screen at `size` and told its displays.
fn open_desktop_window(rig: &Rig, wm: u32, size: [u32; 2]) -> Vec<String> {
    let mut w = CmdWriter::new(wm);
    w.window_create(WIN, window_kind::NORMAL, Id::NONE, [0.0, 0.0, 300.0, 200.0], false);
    rig.hal.submit(&w.buf());
    let (mut placed, mut ready, mut outputs) = (false, false, None);
    pump_sid_until(&rig.hal, wm, |e| {
        match e {
            HalEvent::Geom { w, h, x, y, .. } => placed |= [x, y, w, h] == [0.0, 0.0, f64::from(size[0]), f64::from(size[1])],
            HalEvent::FrameReady { .. } => ready = true,
            HalEvent::DirectDisplays { inventory, .. } => outputs = Some(output_names(inventory)),
            _ => {}
        }
        placed && ready && outputs.is_some()
    });
    outputs.unwrap_or_default()
}

/// The WM asks for a virtual display (the panels off); answers once its window has the `drawn` size.
#[cfg(target_os = "linux")]
fn show_virtual_display(rig: &Rig, wm: u32, req: u64, mode: &str, drawn: [u32; 2]) -> Vec<String> {
    let mut w = CmdWriter::new(wm);
    w.direct_display_virtual(req, 2, &makepad_hal::buffers::pack_strs(&[mode, "off"]));
    rig.hal.submit(&w.buf());
    let (mut answered, mut placed, mut outputs) = (false, false, None);
    pump_sid_until(&rig.hal, wm, |e| {
        match e {
            HalEvent::DirectDisplayResult { req: r, ok, message, .. } if r == req => {
                assert!(ok, "{}", String::from_utf8_lossy(message));
                answered = true;
            }
            HalEvent::Geom { w, h, .. } => placed |= [w, h] == drawn.map(f64::from),
            HalEvent::DirectDisplays { inventory, .. } => outputs = Some(output_names(inventory)),
            _ => {}
        }
        answered && placed && outputs.is_some()
    });
    outputs.unwrap_or_default()
}

#[cfg(target_os = "linux")]
#[test]
fn completions_include_uploads_and_reads_without_an_intervening_frame() {
    let rig = Rig::with_desktop(true);
    let hal = &rig.hal;
    let wm = open_root(&rig, 0xA11, 0, true).session;
    open_desktop_window(&rig, wm, [1280, 720]);
    show_virtual_display(&rig, wm, 7, "128x64@60", [128, 64]);
    let mut draw = CmdWriter::new(wm);
    clear_frame(&mut draw, 1);
    hal.submit(&draw.buf());
    rig.gate.entered.recv_timeout(WAIT).expect("desktop reached JS0");

    let sid = rig.info.session;
    let idle = hal.frame_completion(sid).unwrap().poll();
    let mut upload = CmdWriter::new(sid);
    upload.texture_create(TEX, usage::SAMPLED, format::RGBA8, 1, 1, [1, 1], Attr::default());
    upload.texture_update_owned(TEX, 0, [0, 0, 1, 1], 0, vec![1, 2, 3, 4]);
    hal.submit(&upload.buf());
    let uploaded = hal.frame_completion(sid).unwrap();
    let mut read = CmdWriter::new(sid);
    read.texture_readback(TEX, 37, [0, 0, 1, 1]);
    hal.submit(&read.buf());
    let copied = hal.frame_completion(sid).unwrap();
    let pending = (uploaded.poll().is_none(), copied.poll().is_none());
    rig.gate.release.send(()).unwrap();
    assert!(matches!(idle, Some(Ok(None))));
    assert_eq!(pending, (true, true));
    assert!(matches!(uploaded.wait(WAIT), Some(Ok(None))));
    assert!(matches!(copied.wait(WAIT), Some(Ok(None))));
    rig.until(|event| match event {
        HalEvent::Readback { req: 37, status, lease, .. } => {
            assert_eq!(status, readback::OK);
            // SAFETY: this test is the sole consumer of this event's lease.
            let bytes = unsafe { makepad_hal::lease::Held::from_payload(lease) }.unwrap();
            assert_eq!(&*bytes, &[1, 2, 3, 4]);
            true
        }
        _ => false,
    });
    hal.before_exit();
}

#[cfg(target_os = "linux")]
#[test]
fn the_desktop_can_record_one_frame_while_the_previous_window_is_drawing() {
    let rig = Rig::with_desktop(true);
    let hal = &rig.hal;
    let wm = open_root(&rig, 0xA11, 0, true).session;
    open_desktop_window(&rig, wm, [1280, 720]);
    show_virtual_display(&rig, wm, 7, "128x64@60", [128, 64]);
    let submit = |frame| {
        let mut w = CmdWriter::new(wm);
        clear_frame_color(&mut w, frame, [1.0, 0.0, 0.0, 1.0]);
        hal.submit(&w.buf());
        hal.frame_completion(wm).unwrap()
    };
    let request = || {
        let mut w = CmdWriter::new(wm);
        w.frame_request(WIN);
        hal.submit(&w.buf());
        hal.clock_advance(100_000_000);
        let mut store = EventStore::new(wm, 128, 4096);
        let mut buf = store.buf();
        let n = hal.pump(0, &mut buf);
        store.reader(n, buf.arena_len).filter(|(_, e)| matches!(e, HalEvent::FrameReady { .. })).count()
    };
    let first = submit(1);
    rig.gate.entered.recv_timeout(WAIT).expect("first window reached JS0");
    let ready = request();
    let second = submit(2);
    let extra = request();
    let pending = first.poll().is_none() && second.poll().is_none() && rig.links.0.try_read().is_none();
    rig.gate.release.send(()).unwrap();
    assert_eq!((ready, extra), (1, 0));
    assert!(pending, "recording permission is independent of scanout and fences");
    assert!(matches!(first.wait(WAIT), Some(Ok(None))));
    assert!(matches!(second.wait(WAIT), Some(Ok(None))));
    assert_eq!(rig.links.0.try_read().unwrap().frame.frame, 2);
    hal.before_exit();
}

/// The launched WM draws on head 1 beside the scope: full screen at the virtual display's
/// size, published to the screen encoder, drawn only when it asks, never on the panel.
#[cfg(target_os = "linux")]
#[test]
fn the_launched_wm_draws_its_own_head_beside_the_scope() {
    let rig = Rig::with_desktop(true);
    let (scanout, _) = rig.links;
    let scope = rig.info.session;
    let wm_info = open_root(&rig, 0xA11, 0, true);
    let wm = wm_info.session;
    assert_eq!((wm_info.max_window, rig.info.max_window), ([4096, 4096], [W, H]), "only the desktop outgrows the panel");
    assert_eq!(scanout.size(), Some([1280, 720]), "headless: the default desktop");
    assert!(open_desktop_window(&rig, wm, [1280, 720]).is_empty(), "no HDMI and no virtual display yet, never the panel");
    assert_eq!(show_virtual_display(&rig, wm, 7, "128x64@60", [128, 64]), ["virtual"]);
    assert_eq!(scanout.size(), Some([W, H]));
    assert!(scanout.try_read().is_none(), "nothing drawn yet");

    // 1. Its frame is complete once the GPU drew it and it was published, not before.
    let mut w = CmdWriter::new(wm);
    clear_frame_color(&mut w, 1, [1.0, 0.0, 0.0, 1.0]);
    rig.hal.submit(&w.buf());
    rig.gate.entered.recv_timeout(WAIT).expect("the WM's frame reached the GPU");
    let completion = rig.hal.frame_completion(wm).expect("a completion");
    assert!(completion.poll().is_none() && scanout.try_read().is_none());
    let idle_panel = rig.hal.frame_completion(scope).expect("a completion");
    assert!(matches!(idle_panel.poll(), Some(Ok(None))), "the scope's head has nothing in flight");
    rig.gate.release.send(()).unwrap();
    assert!(matches!(completion.wait(WAIT), Some(Ok(None))), "answered with no pump turning");
    let read = scanout.try_read().expect("the published frame");
    let frame = read.frame;
    assert_eq!((frame.width, frame.height, frame.stride_bytes, frame.frame), (W, H, W * 4, 1));
    assert!(frame.pa != 0 && frame.len >= (W * H * 4) as usize);
    assert_eq!(rig.hw.ram().lock().unwrap().read_u32_pa(frame.pa), Some(0xFFFF_0000), "BGRA red in the encoder's buffer");
    assert!(scanout.is_reading(frame.pa) && scanout.try_read().is_none(), "one reader holds it");
    drop(read);
    assert!(!scanout.is_reading(frame.pa));
    pump_sid_until(&rig.hal, wm, |e| matches!(e, HalEvent::FrameDone { frame: 1, .. }));
    let pixel = |sid| rig.hal.window_pixels(sid, None).expect("presented pixels").rgba[0..4].to_vec();
    assert_eq!(pixel(wm), [255, 0, 0, 255]);

    // 2. The scope draws on the panel and sees DSI-1 alone; the desktop's frame stays.
    let mut w = rig.window();
    clear_frame_color(&mut w, 1, [0.0, 0.0, 1.0, 1.0]);
    rig.hal.submit(&w.buf());
    let mut panel_outputs = None;
    pump_sid_until(&rig.hal, scope, |e| {
        if let HalEvent::DirectDisplays { inventory, .. } = e { panel_outputs = Some(output_names(inventory)); }
        matches!(e, HalEvent::FrameDone { frame: 1, .. })
    });
    if panel_outputs.is_none() {
        pump_sid_until(&rig.hal, scope, |e| match e {
            HalEvent::DirectDisplays { inventory, .. } => { panel_outputs = Some(output_names(inventory)); true }
            _ => false,
        });
    }
    assert_eq!(panel_outputs.unwrap(), ["DSI-1"]);
    assert_eq!((pixel(scope), pixel(wm)), (vec![0, 0, 255, 255], vec![255, 0, 0, 255]));
    assert_eq!(scanout.try_read().map(|r| (r.frame.pa, r.frame.frame)), Some((frame.pa, 1)), "the scope never publishes");

    // 3. Idle: no beats and no GPU work until the WM asks for a frame.
    let jobs = rig.hw.executed_jobs().len();
    pump_sid_for(&rig.hal, wm, Duration::from_millis(80), |e| assert!(!matches!(e, HalEvent::FrameReady { .. }), "an idle desktop beats"));
    assert_eq!(rig.hw.executed_jobs().len(), jobs, "an idle desktop costs no GPU time");
    let mut w = CmdWriter::new(wm);
    w.frame_request(WIN);
    rig.hal.submit(&w.buf());
    pump_sid_until(&rig.hal, wm, |e| matches!(e, HalEvent::FrameReady { .. }));

    // 4. Closed: nothing is published; its buffers are freed behind its queued work, before a
    // relaunched WM draws.
    assert!(rig.hal.close(wm));
    assert_eq!(scanout.size(), None);
    let wm = open_root(&rig, 0xA12, 0, true).session;
    assert!(open_desktop_window(&rig, wm, [1280, 720]).is_empty(), "a relaunched WM starts headless");
    assert_eq!(show_virtual_display(&rig, wm, 8, "128x64@60", [128, 64]), ["virtual"]);
    let mut w = CmdWriter::new(wm);
    clear_frame_color(&mut w, 1, [0.0, 1.0, 0.0, 1.0]);
    rig.hal.submit(&w.buf());
    pump_sid_until(&rig.hal, wm, |e| matches!(e, HalEvent::FrameDone { frame: 1, .. }));
    assert_eq!(rig.freed.lock().unwrap().iter().filter(|&&pa| pa == frame.pa).count(), 1, "the closed desktop's buffer is freed once");
    let relaunched = scanout.try_read().expect("the relaunched desktop's frame").frame;
    assert_eq!(rig.hw.ram().lock().unwrap().read_u32_pa(relaunched.pa), Some(0xFF00_FF00));
    rig.hal.before_exit();
}

/// An app in the WM that always has frames queued (a scope viewer on a slow GPU) takes neither the
/// WM's beat nor the panel's, and its frames reach the texture the WM samples, also at a new size.
#[test]
fn a_busy_child_of_the_wm_leaves_both_heads_their_beats_and_shows_its_frames() {
    const RED: [f32; 4] = [1.0, 0.0, 0.0, 1.0];
    const GREEN: [f32; 4] = [0.0, 1.0, 0.0, 1.0];
    let rig = Rig::with_desktop(true);
    let hal = &rig.hal;
    let scope = rig.info.session;
    hal.submit(&rig.window().buf());
    let wm = open_root(&rig, 0xA11, 0, true).session;
    open_desktop_window(&rig, wm, [1280, 720]);
    let child = open_root(&rig, 0xC01, wm, false).session;
    let draw = |frame, rgba| {
        let mut w = CmdWriter::new(child);
        clear_frame_color(&mut w, frame, rgba);
        hal.submit(&w.buf());
    };
    let mut w = CmdWriter::new(child);
    w.window_create(WIN, window_kind::NORMAL, Id::NONE, [0.0, 0.0, 32.0, 16.0], false);
    hal.submit(&w.buf());
    draw(1, RED);
    draw(2, RED);
    rig.gate.entered.recv_timeout(WAIT).expect("the child's frame reached the GPU");

    // 1. Both heads beat while the child's frames keep the GPU.
    let drawn = hal.frame_completion(child).expect("a completion");
    for sid in [wm, scope] {
        let mut w = CmdWriter::new(sid);
        w.frame_request(WIN);
        hal.submit(&w.buf());
        let mut ready = false;
        let asked = Instant::now();
        while !ready && asked.elapsed() < WAIT / 3 {
            pump_sid_for(hal, sid, Duration::from_millis(20), |e| ready |= matches!(e, HalEvent::FrameReady { .. }));
        }
        assert!(ready, "session {sid} waits for the child's frames");
    }
    assert!(drawn.poll().is_none(), "the child's frames are still on the GPU");
    rig.gate.release.send(()).unwrap();

    // 2. The WM hears of the frames and samples them, at the old size and then at the new one.
    let shown = |frame| {
        let (mut size, mut alias) = (None, Id::NONE);
        pump_sid_until(hal, wm, |e| match e {
            HalEvent::ChildWindow { w, h, .. } => { size = Some([w, h]); false }
            HalEvent::ChildFrame { texture, frame: f, .. } => { alias = texture; f >= frame }
            _ => false,
        });
        let mut w = CmdWriter::new(wm);
        w.texture_readback(alias, frame as u32, [0, 0, 1, 1]);
        hal.submit(&w.buf());
        let mut pixel = Vec::new();
        pump_sid_until(hal, wm, |e| match e {
            HalEvent::Readback { req, status, lease, .. } if req == frame as u32 => {
                assert_eq!(status, readback::OK, "the WM samples nothing for frame {frame}");
                // SAFETY: this test is the sole consumer of this event's lease.
                pixel = unsafe { makepad_hal::lease::Held::from_payload(lease) }.unwrap().to_vec();
                true
            }
            _ => false,
        });
        (size, pixel)
    };
    assert_eq!(shown(2).1, [255, 0, 0, 255]);
    let mut w = CmdWriter::new(wm);
    w.child_geom(WIN, child, [64.0, 32.0], 1.0);
    hal.submit(&w.buf());
    draw(3, GREEN);
    draw(4, GREEN);
    assert_eq!(shown(4), (Some([64, 32]), vec![0, 255, 0, 255]));

    // 3. All three go on drawing.
    draw(5, RED);
    draw(6, RED);
    for (sid, frame) in [(wm, 1), (scope, 1)] {
        let mut w = CmdWriter::new(sid);
        clear_frame(&mut w, frame);
        hal.submit(&w.buf());
        pump_sid_until(hal, sid, |e| matches!(e, HalEvent::FrameDone { frame: 1, .. }));
    }
    pump_sid_until(hal, child, |e| matches!(e, HalEvent::FrameDone { frame: 6, .. }));
    hal.before_exit();
}

/// A reader that asks for completions and never looks at them holds up neither head: the GPU
/// thread leaves its answer and goes on, and only the sessions' own events tell of the frames.
#[cfg(target_os = "linux")]
#[test]
fn with_one_reader_never_polling_both_heads_still_finish_their_frames() {
    let rig = Rig::with_desktop(false);
    let scope = rig.info.session;
    let wm = open_root(&rig, 0xA11, 0, true).session;
    open_desktop_window(&rig, wm, [1280, 720]);
    show_virtual_display(&rig, wm, 7, "128x64@60", [128, 64]);
    let mut panel = rig.window();
    let mut desktop = CmdWriter::new(wm);
    let mut never_polled = Vec::new();
    for frame in 1..=4 {
        clear_frame_color(&mut panel, frame, [0.0, 0.0, 1.0, 1.0]);
        rig.hal.submit(&panel.buf());
        never_polled.push(rig.hal.frame_completion(scope).expect("a completion"));
        clear_frame_color(&mut desktop, frame, [1.0, 0.0, 0.0, 1.0]);
        rig.hal.submit(&desktop.buf());
        let read = rig.hal.frame_completion(wm).expect("a completion");
        assert!(matches!(read.wait(WAIT), Some(Ok(None))), "the desktop's frame {frame}");
        for sid in [scope, wm] {
            pump_sid_until(&rig.hal, sid, |e| matches!(e, HalEvent::FrameDone { frame: f, .. } if f == frame));
        }
        panel = CmdWriter::new(scope);
        desktop = CmdWriter::new(wm);
    }
    drop(never_polled);
    rig.hal.before_exit();
}

/// Desk Link's viewer input reaches the WM alone, through its own queue; the scope's touch
/// never reaches the WM.
#[test]
fn viewer_input_drives_the_wm_alone_and_touch_drives_the_scope_alone() {
    const KEY_A: u16 = 30;
    let rig = Rig::with_desktop(false);
    let (_, remote) = rig.links;
    let scope = rig.info.session;
    let wm = open_root(&rig, 0xA11, 0, true).session;
    open_desktop_window(&rig, wm, [1280, 720]);
    let mut w = rig.window();
    clear_frame_color(&mut w, 1, [0.0, 0.0, 1.0, 1.0]);
    rig.hal.submit(&w.buf());
    pump_sid_until(&rig.hal, scope, |e| matches!(e, HalEvent::FrameDone { frame: 1, .. }));
    fn is_input(e: &HalEvent<'_>) -> bool {
        matches!(e, HalEvent::MouseMove { .. } | HalEvent::MouseDown { .. } | HalEvent::KeyDown { .. } | HalEvent::Text { .. })
    }

    // A viewer moves to (40, 30), clicks and types `a`: one wake per report.
    let viewer = [
        (EV_ABS, ABS_X, 40), (EV_ABS, ABS_Y, 30), (EV_SYN, SYN_REPORT, 0),
        (EV_KEY, makepad_os_wm::input::BTN_LEFT, 1), (EV_SYN, SYN_REPORT, 0),
        (EV_KEY, KEY_A, 1), (EV_SYN, SYN_REPORT, 0),
    ];
    let wakes: Vec<u32> = viewer.iter().filter_map(|&(kind, code, value)| remote.push(kind, code, value)).collect();
    assert_eq!(wakes, [wm, wm, wm]);
    rig.hal.wake_session(wm);
    let (mut moved, mut pressed, mut keyed, mut typed) = (false, false, false, false);
    pump_sid_until(&rig.hal, wm, |e| {
        match e {
            HalEvent::MouseMove { x, y, mods, .. } => {
                assert_ne!(mods & input::MOD_INJECTED, 0);
                moved |= (x, y) == (40.0, 30.0);
            }
            HalEvent::MouseDown { x, y, button, .. } => pressed = (x, y, button) == (40.0, 30.0, 1),
            HalEvent::KeyDown { key, repeat, .. } => keyed = (key, repeat) == (u32::from(KEY_A), false),
            HalEvent::Text { text, .. } => typed = text == b"a",
            _ => {}
        }
        moved && pressed && keyed && typed
    });
    pump_sid_for(&rig.hal, scope, Duration::from_millis(40), |e| assert!(!is_input(&e), "the viewer's input reached the scope"));

    // A viewer's window larger than what is drawn for it: the pointer reaches the drawn pixels'
    // corners, exactly, and nothing past them.
    show_virtual_display(&rig, wm, 1, "2236x1570@120", [1536, 1080]);
    for ([x, y], at) in [([0, 0], (0.0, 0.0)), ([1535, 1079], (1535.0, 1079.0)), ([767, 539], (767.0, 539.0)), ([1600, 1200], (1535.0, 1079.0))] {
        for (kind, code, value) in [(EV_ABS, ABS_X, x), (EV_ABS, ABS_Y, y), (EV_SYN, SYN_REPORT, 0)] { remote.push(kind, code, value); }
        rig.hal.wake_session(wm);
        pump_sid_until(&rig.hal, wm, |e| matches!(e, HalEvent::MouseMove { x, y, .. } if (x, y) == at));
    }

    // The panel's touch goes to the scope.
    {
        let mut q = rig.input.lock().unwrap();
        q.push_back(VirtioInputEvent::new(EV_KEY, BTN_TOUCH, 1));
        q.push_back(VirtioInputEvent::new(EV_ABS, ABS_X, 64));
        q.push_back(VirtioInputEvent::new(EV_ABS, ABS_Y, 20));
        q.push_back(VirtioInputEvent::new(EV_SYN, SYN_REPORT, 0));
        q.push_back(VirtioInputEvent::new(EV_KEY, BTN_TOUCH, 0));
        q.push_back(VirtioInputEvent::new(EV_SYN, SYN_REPORT, 0));
    }
    pump_sid_until(&rig.hal, scope, |e| matches!(e, HalEvent::MouseDown { x, .. } if x == 64.0));
    pump_sid_for(&rig.hal, wm, Duration::from_millis(40), |e| assert!(!is_input(&e), "the panel's touch reached the WM"));

    // Without the desktop, viewer input is dropped.
    assert!(rig.hal.close(wm));
    assert_eq!(remote.push(EV_SYN, SYN_REPORT, 0), None);
    rig.hal.before_exit();
}

/// Only the launched WM, a privileged root domain, takes the desktop head; every other session
/// draws on the panel as before.
#[test]
fn only_the_launched_wm_takes_the_desktop_head() {
    // No WM launched: even a privileged root stays on the panel and no desktop exists.
    let rig = Rig::new(false);
    let (scanout, remote) = rig.links;
    assert_eq!(open_root(&rig, 0xA11, 0, true).max_window, [W, H]);
    assert_eq!((scanout.size(), remote.push(EV_SYN, SYN_REPORT, 0)), (None, None));
    rig.hal.before_exit();

    let rig = Rig::with_desktop(false);
    let (scanout, _) = rig.links;
    assert_eq!(open_root(&rig, 0xB01, 0, false).max_window, [W, H], "an unprivileged root draws on the panel");
    assert_eq!(scanout.size(), None);
    let wm = open_root(&rig, 0xA11, 0, true).session;
    assert_eq!(scanout.size(), Some([1280, 720]));
    assert_eq!(open_root(&rig, 0xA12, 0, true).max_window, [W, H], "one desktop: a second privileged root stays on the panel");
    assert_eq!(open_root(&rig, 0xC01, wm, false).max_window, [4096, 4096], "the WM's children draw on its head");
    rig.hal.before_exit();
}
