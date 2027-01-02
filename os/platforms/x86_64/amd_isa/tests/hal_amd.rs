//! Host integration tests for `os/relax_host/src/hal_amd.rs`, driving the real
//! `AmdBackend` on `makepad_os_amd::mock_hw::MockAmdHw` with compiled `MKPAMD1` `DrawQuad`
//! shaders, `CmdWriter` `FramePacket`s, double-buffered DCN scanout flips, and pointer input.
//!
//! Run with:
//! `RUSTFLAGS="--cfg makepad_os -D warnings" cargo test --manifest-path os/platforms/x86_64/amd_isa/Cargo.toml --test hal_amd`
#![cfg(makepad_os)]

#[allow(dead_code)]
#[path = "../../../../relax_host/src/hal_amd.rs"]
mod hal_amd;
#[path = "../../../../relax_host/src/hal_pci_window.rs"]
mod hal_pci_window;

use std::collections::VecDeque;
use std::sync::{Arc, Mutex};

use hal_amd::{arch_for_family, AmdBackend, FbTarget, InputPoller};
use makepad_hal::buffers::{CmdWriter, EventStore};
use makepad_hal::events::HalEvent;
use makepad_hal::types::*;
use makepad_hal::{Backend, BackendCtx, Hal};
use makepad_os_amd::dev::AmdDevice;
use makepad_os_amd::eng3d::ColorTargetFormat;
use makepad_os_amd::mmu::{VmFlags, PAGE_SIZE};
use makepad_os_amd::mock_hw::{FakeClock, MockAmdDoorbell, MockAmdHw, MockGpuAlloc, VmAccessKind};
use makepad_os_amd::pci::AmdGpuFamily;
use makepad_os_amd::{GpuAlloc, GpuBuf};
use makepad_os_amd_isa::binary::AmdDrawBinary;
use makepad_os_amd_isa::isa::AmdArch;
use makepad_os_core::abi::{VirtioInputEvent, EV_ABS, EV_KEY, EV_SYN};
use makepad_os_core::drv::Mmio;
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
// SAFETY: Each unit test constructs a local `Hal` and drives it strictly on its own test thread.
unsafe impl<T> Send for TestSend<T> {}

impl Mmio for TestSend<MockAmdHw> {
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

impl Mmio for TestSend<MockAmdDoorbell> {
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
    fn vram_size(&self) -> u64 {
        self.0.vram_size()
    }
    fn read_vram(&self, offset: u64, dst: &mut [u8]) -> bool {
        self.0.read_vram(offset, dst)
    }
    fn write_vram(&mut self, offset: u64, src: &[u8]) -> bool {
        self.0.write_vram(offset, src)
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

fn compile_amd_quad(arch: AmdArch) -> Vec<u8> {
    let mut host = ScriptVmHost::new(0i32, ());
    let mut vm = ScriptVm { host: host.host_context(), bx: Box::new(ScriptVmBase::new()) };
    vm.capture_errors();
    let value = vm.eval(ScriptMod::new("", "", "test_amd_quad.splash", 0, 0, TEST_DRAW_QUAD, &[]));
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
    let raw = AmdDrawBinary::compile_dialect_for_arch(arch, &output, &mut ir, &vm)
        .expect("MKPAMD1 compile");
    let bin = AmdDrawBinary::decode(&raw).expect("MKPAMD1 decode");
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
fn amd_backend_submits_draw_quad_flips_dcn_and_delivers_frame_done_and_pixels() {
    let mkpamd = compile_amd_quad(AmdArch::Gfx11Rdna3);
    let (w, h) = (128u32, 64u32);
    let stride = w * 4;

    let (hw, db, alloc, dev_id) = MockAmdHw::new(AmdGpuFamily::Gfx11Rdna3, 16 * 1024 * 1024, w, h);
    let hw_probe = hw.clone();
    let input_q = Arc::new(Mutex::new(VecDeque::new()));
    let input_q_backend = input_q.clone();

    let hal = Hal::new();
    let setup = Mutex::new(Some((TestSend(hw), TestSend(db), TestSend(alloc), dev_id)));
    hal.register_backend(
        backend_id::AMD,
        Box::new(move |_ctx: &BackendCtx| {
            let (hw, db, alloc, dev_id) = setup.lock().unwrap().take().ok_or("already opened")?;
            let clock = TestSend(FakeClock::default());
            let mut dev = AmdDevice::init(hw, db, &clock, alloc, dev_id).map_err(|e| format!("{e:?}"))?;
            let fb_a = dev.alloc.alloc_gpu((stride * h) as usize, PAGE_SIZE).ok_or("fb_a OOM")?;
            let fb_b = dev.alloc.alloc_gpu((stride * h) as usize, PAGE_SIZE).ok_or("fb_b OOM")?;
            let front = FbTarget {
                buf: fb_a,
                width: w,
                height: h,
                stride_bytes: stride,
                format: ColorTargetFormat::Bgra8888Linear,
                owned: true,
            };
            let back = FbTarget { buf: fb_b, ..front };
            let backend = AmdBackend::from_device_double_buffered(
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

    // Open with backend_id::AUTO on makepad_os -> must select registered AMD backend.
    let info = hal.open(&OpenReq {
        backend: backend_id::AUTO,
        app_key: 0xA4D1,
        flags: 0,
        dpi_hint: 1.0,
        parent: 0,
    });
    assert_ne!(info.session, 0);
    assert_eq!(info.backend, backend_id::AMD);
    assert_eq!(info.dialect, dialect::AMDGPU);
    assert_eq!(info.vendor_id, 0x1002);
    assert_eq!(info.max_window, [w, h]);
    assert_ne!(info.flags & info_flags::DIRECT_DISPLAY, 0);
    assert_ne!(info.flags & info_flags::DISPLAY_CLOCK, 0);

    let baseline = hw_probe.live_allocations();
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

    let blob = CmdWriter::pipeline_blob(PipelineDesc::default(), &mkpamd, &[], &[]);
    cw.pipeline_create(pipe, dialect::AMDGPU, Attr::default(), &blob);

    // Submit 2 frames to verify double-buffered DCN flip alternation.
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

    // Both domains use the desktop's window id. Each clear must stay on the
    // owning adapter's private texture, including the padded end of each row.
    let hidden = makepad_hal::session::HiddenSession::new(&hal);
    let parent = hidden.id();
    let mut children = Vec::new();
    for (req, color) in [(1, [1., 0., 0., 1.]), (2, [0., 0., 1., 1.])] {
        let launch = hal.with_world(|world| world.start_domain(parent, req, "app".into(), String::new()));
        let info = hal.open(&OpenReq { backend: backend_id::AMD, parent, app_key: launch.app_key, ..Default::default() });
        assert_eq!(info.session, launch.domain);
        assert_eq!(info.flags & (info_flags::EMBEDDED | info_flags::DIRECT_DISPLAY), info_flags::EMBEDDED);
        children.push(info.session);
        let mut create = CmdWriter::new(info.session);
        create.window_create(win, window_kind::NORMAL, Id::NONE, [0., 0., 17., 5.], false);
        hal.submit(&create.buf());
        assert!(hal.window_pixels(info.session, Some(win)).is_none());
        let mut draw = CmdWriter::new(info.session);
        draw.frame_begin(1, FrameMeta::default());
        draw.pass(Pass { kind: pass_kind::DRAW, color: [Id::NONE; 4], depth: Id::NONE,
            load: [pass_load::CLEAR; 5], clear: [color; 4], ..Default::default() });
        draw.frame_end(win, target::WINDOW);
        hal.submit(&draw.buf());
    }
    for (child, rgba) in children.iter().copied().zip([[255, 0, 0, 255], [0, 0, 255, 255]]) {
        let px = hal.window_pixels(child, Some(win)).unwrap();
        assert_eq!((px.w, px.h, px.rgba.len()), (17, 5, 17 * 5 * 4));
        assert!(px.rgba.chunks_exact(4).all(|p| p == rgba));
        assert!(hal.window_pixels(child, Some(Id::new(win.index, win.gen + 1))).is_none());
        hal.with_world(|world| {
            let s = world.session(child).unwrap();
            let front = s.windows.get(child, win).unwrap().val.embedded.unwrap().front;
            let texture = s.textures.get(child, front).unwrap();
            let entry = s.ledger.get(makepad_hal::ledger::Kind::Texture, front.index).unwrap();
            assert_eq!(texture.val.bytes, PAGE_SIZE as u64);
            assert_eq!((entry.gen, entry.bytes), (front.gen, texture.val.bytes));
        });
    }
    assert_eq!(hw_probe.executed_clears().len(), 4);

    // Push pointer move + button press through InputPoller.
    {
        let mut q = input_q.lock().unwrap();
        q.push_back(VirtioInputEvent::new(EV_ABS, 0, 42));
        q.push_back(VirtioInputEvent::new(EV_ABS, 1, 24));
        q.push_back(VirtioInputEvent::new(EV_SYN, 0, 0));
        q.push_back(VirtioInputEvent::new(EV_KEY, 0x110, 1));
        q.push_back(VirtioInputEvent::new(EV_KEY, 0x110, 0));
    }

    let mut child_events = EventStore::new(children[0], 32, 4096);
    hal.pump(0, &mut child_events.buf());
    assert_eq!(input_q.lock().unwrap().len(), 5);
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
    assert!(saw_pipe_ready, "PipelineReady must fire for MKPAMD1 pipeline");
    assert_eq!(frame_dones, 2, "expected 2 FrameDone events");
    assert!(saw_mouse_move && saw_mouse_down && saw_mouse_up, "mouse events missing");

    // Verify hardware execution telemetry: 2 PM4 draws, 2 DCN scanout flips, 0 VM faults.
    let executed = hw_probe.executed_draws();
    assert_eq!(executed.len(), 2, "expected 2 hardware PM4 draws");
    let (_, _, _, _, gfx_fences, dcn_flips) = hw_probe.stats();
    assert!(gfx_fences >= 3, "expected init fence + 2 frame fences, got {gfx_fences}");
    assert_eq!(dcn_flips, 2, "expected 2 double-buffered DCN flips");
    assert!(hw_probe.vm_faults().is_empty(), "unexpected AMD GPU VM faults");

    // Verify non-zero RGBA8 readback matching frame 2's clear color (0.8, 0.3, 0.2, 1.0).
    let pixels = hal.window_pixels(sid, Some(win)).expect("window_pixels");
    assert_eq!((pixels.w, pixels.h), (w, h));
    assert_eq!(pixels.rgba.len(), (w * h * 4) as usize);
    let r = pixels.rgba[0];
    let g = pixels.rgba[1];
    let b = pixels.rgba[2];
    let a = pixels.rgba[3];
    assert!(
        r >= 200 && (70..=85).contains(&g) && (45..=60).contains(&b) && a == 255,
        "unexpected pixel RGBA=({r},{g},{b},{a})"
    );

    drop(hidden);
    for child in children {
        assert!(hal.window_pixels(child, Some(win)).is_none());
    }
    // The session owns one texture, three buffers, and two executable shader allocations.
    let mut resources = hw_probe.live_allocations();
    resources.retain(|buf| !baseline.contains(buf));
    assert_eq!(resources.len(), 6);
    for buf in &resources {
        assert_eq!(hw_probe.probe_vm_access(0, buf.pa, VmAccessKind::Read), Some(buf.pa));
    }

    let mut retire = CmdWriter::new(sid);
    retire.texture_destroy(tex);
    retire.buffer_destroy(vb);
    retire.pipeline_destroy(pipe);
    hal.submit(&retire.buf());
    let remaining = hw_probe.live_allocations();
    assert_eq!(remaining.len(), baseline.len() + 2);
    for buf in &resources {
        let expected = remaining.contains(buf).then_some(buf.pa);
        assert_eq!(hw_probe.probe_vm_access(0, buf.pa, VmAccessKind::Read), expected);
    }
    assert!(hal.close(sid));
    let after_close = hw_probe.live_allocations();
    for buf in &resources {
        assert!(!after_close.contains(buf));
        assert_eq!(hw_probe.probe_vm_access(0, buf.pa, VmAccessKind::Read), None);
    }
    hal.before_exit();
}

#[test]
fn amd_backend_setup_oom_retires_owned_scanout() {
    let bytes = 1024 * 1024;
    let (hw, db, alloc, id) = MockAmdHw::new(AmdGpuFamily::Gfx11Rdna3, bytes, 0, 0);
    let clock = TestSend(FakeClock::default());
    // from_device takes ownership of the device, including its rings and page tables.
    let baseline = hw.live_allocations();
    assert!(baseline.is_empty());
    let mut dev = AmdDevice::init(TestSend(hw.clone()), TestSend(db), &clock, TestSend(alloc), id).unwrap();
    // Leave room for the dummy texture only.
    let used: usize = hw.live_allocations().iter().map(|b| b.len).sum();
    assert!(used > 0);
    let buf = dev.alloc.alloc_gpu(bytes - used - PAGE_SIZE, PAGE_SIZE).unwrap();
    dev.map_identity_and_flush(&clock, buf.pa, buf.len, VmFlags::DMA_RW).unwrap();
    assert_eq!(hw.probe_vm_access(0, buf.pa, VmAccessKind::Read), Some(buf.pa));
    let fb = FbTarget {
        buf, width: 64, height: 64, stride_bytes: 256,
        format: ColorTargetFormat::Bgra8888Linear, owned: true,
    };
    let result = AmdBackend::from_device(dev, clock, hal_amd::NoInput, fb);
    assert_eq!(result.err().as_deref(), Some("AMD dummy texture or uniform arena OOM"));
    assert_eq!(hw.live_allocations(), baseline);
    assert_eq!(hw.probe_vm_access(0, buf.pa, VmAccessKind::Read), None);
}

#[test]
fn amd_backend_runs_across_gfx9_rdna2_and_rdna3() {
    for family in [
        AmdGpuFamily::Gfx9Vega,
        AmdGpuFamily::Gfx10_3Rdna2,
        AmdGpuFamily::Gfx11Rdna3,
    ] {
        let arch = arch_for_family(family);
        let mkpamd = compile_amd_quad(arch);
        let (w, h) = (64u32, 32u32);
        let stride = w * 4;

        let (hw, db, alloc, dev_id) = MockAmdHw::new(family, 8 * 1024 * 1024, w, h);
        let hw_probe = hw.clone();
        let hal = Hal::new();
        let setup = Mutex::new(Some((TestSend(hw), TestSend(db), TestSend(alloc), dev_id)));
        hal.register_backend(
            backend_id::AMD,
            Box::new(move |_ctx: &BackendCtx| {
                let (hw, db, alloc, dev_id) = setup.lock().unwrap().take().ok_or("already opened")?;
                let clock = TestSend(FakeClock::default());
                let mut dev = AmdDevice::init(hw, db, &clock, alloc, dev_id).map_err(|e| format!("{e:?}"))?;
                let fb_buf = dev.alloc.alloc_gpu((stride * h) as usize, PAGE_SIZE).ok_or("fb OOM")?;
                let fb = FbTarget {
                    buf: fb_buf,
                    width: w,
                    height: h,
                    stride_bytes: stride,
                    format: ColorTargetFormat::Bgra8888Linear,
                    owned: true,
                };
                let backend = AmdBackend::from_device(dev, clock, hal_amd::NoInput, fb)?;
                Ok(Box::new(backend) as Box<dyn Backend>)
            }),
        );

        let info = hal.open(&OpenReq {
            backend: backend_id::AMD,
            app_key: 0xA4D2,
            flags: 0,
            dpi_hint: 1.0,
            parent: 0,
        });
        assert_ne!(info.session, 0, "{family:?}: open failed");
        assert_eq!((info.backend, info.dialect), (backend_id::AMD, dialect::AMDGPU));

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
        let blob = CmdWriter::pipeline_blob(PipelineDesc::default(), &mkpamd, &[], &[]);
        cw.pipeline_create(pipe, dialect::AMDGPU, Attr::default(), &blob);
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

        assert_eq!(hw_probe.executed_draws().len(), 1, "{family:?}: draw missing");
        let px = hal.window_pixels(sid, Some(win)).expect("pixels");
        assert!(px.rgba[1] >= 220 && px.rgba[3] == 255, "{family:?}: unexpected clear pixel");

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
        assert_eq!(hw_probe.executed_draws().len(), 1 + 2 * (33 + 1 + 33), "{family:?}");
        let [_, one, many] = costs;
        assert!(many < one + 32, "{family:?}: 32 more draws took {} allocations", many - one);
        assert!(hal.close(sid));
        hal.before_exit();
    }
}
