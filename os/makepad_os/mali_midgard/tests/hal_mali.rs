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
use std::sync::{Arc, Mutex};

use dho900_input::ft5422::{
    ABS_MT_POSITION_X, ABS_MT_POSITION_Y, ABS_MT_SLOT, ABS_MT_TRACKING_ID, ABS_X, ABS_Y,
    BTN_TOUCH, SYN_REPORT,
};
use hal_mali::{FbTarget, InputPoller, MaliBackend};
use makepad_hal::buffers::{CmdWriter, EventStore};
use makepad_hal::events::HalEvent;
use makepad_hal::types::*;
use makepad_hal::{Backend, BackendCtx, Hal};
use makepad_os_core::abi::{VirtioInputEvent, EV_ABS, EV_KEY, EV_SYN};
use makepad_os_core::drv::Mmio;
use makepad_os_mali::desc::{ColorTargetFormat, JobType};
use makepad_os_mali::jm::MaliDevice;
use makepad_os_mali::mmu::PAGE_SIZE;
use makepad_os_mali::mock::{FakeClock, MockGpuAlloc, MockMaliHw};
use makepad_os_mali::{GpuAlloc, GpuBuf};
use makepad_os_mali_midgard::binary::MaliDrawBinary;
use makepad_script::shader_backend::ShaderBackend;
use makepad_script::shader_ir_draw::{compile_draw_shader_ir_with, IrCompileOptions};
use makepad_script::{ScriptMod, ScriptVm, ScriptVmBase, ScriptVmHost};

/// Single-threaded host test adapter making `Rc`-backed mock hardware `Send` for `Backend`.
struct TestSend<T>(T);
// SAFETY: Each unit test constructs a local `Hal` and drives it strictly on its own test thread.
unsafe impl<T> Send for TestSend<T> {}

impl Mmio for TestSend<MockMaliHw> {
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

#[test]
fn mali_backend_submits_draw_quad_frame_and_delivers_frame_done_and_pixels() {
    let mkpmal = compile_midgard_quad();
    let (w, h) = (128u32, 64u32);
    let stride = w * 4;

    let (hw, alloc) = MockMaliHw::new(16 * 1024 * 1024);
    let hw_probe = hw.clone();
    let input_q = Arc::new(Mutex::new(VecDeque::new()));
    let input_q_backend = input_q.clone();

    let hal = Hal::new();
    let setup = Mutex::new(Some((TestSend(hw), TestSend(alloc))));
    hal.register_backend(
        backend_id::MALI,
        Box::new(move |_ctx: &BackendCtx| {
            let (hw, alloc) = setup.lock().unwrap().take().ok_or("already opened")?;
            let clock = FakeClock::default();
            let mut dev = MaliDevice::init(hw, &clock, alloc).map_err(|e| format!("{e:?}"))?;
            let fb_buf = dev.alloc.alloc_gpu((stride * h) as usize, PAGE_SIZE).ok_or("fb OOM")?;
            let fb = FbTarget {
                buf: fb_buf,
                width: w,
                height: h,
                stride_bytes: stride,
                format: ColorTargetFormat::Bgra8888Linear,
                owned: true,
            };
            let backend = MaliBackend::from_device(dev, clock, QueueInput(input_q_backend.clone()), fb)?;
            Ok(Box::new(backend) as Box<dyn Backend>)
        }),
    );

    // Open with backend_id::AUTO on makepad_os -> must select registered MALI backend.
    let info = hal.open(&OpenReq {
        backend: backend_id::AUTO,
        app_key: 0xD50,
        flags: 0,
        dpi_hint: 1.0,
        parent: 0,
    });
    assert_ne!(info.session, 0);
    assert_eq!(info.backend, backend_id::MALI);
    assert_eq!(info.dialect, dialect::MIDGARD);
    assert_eq!(info.device_name(), "ARM Mali-T860 MP4");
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

    // 4 unit quad vertices (vec2f) + 6 u16 indices + 2 instances (rect_pos, rect_size, color).
    let vb_data = f32_bytes(&[0.0, 0.0, 1.0, 0.0, 1.0, 1.0, 0.0, 1.0]);
    let ib_data = u16_bytes(&[0, 1, 2, 0, 2, 3]);
    let inst_data = f32_bytes(&[
        -0.5, -0.5, 0.5, 0.5, 1.0, 0.8, 0.0, 1.0,
        0.0, 0.0, 0.5, 0.5, 0.0, 0.8, 1.0, 1.0,
    ]);
    let mut pass_uni_f32 = Vec::new();
    pass_uni_f32.extend_from_slice(&identity_mat4());
    pass_uni_f32.extend_from_slice(&identity_mat4());
    pass_uni_f32.extend_from_slice(&[1.0, 0.5, 0.0, 0.0]);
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

    let blob = CmdWriter::pipeline_blob(PipelineDesc::default(), &mkpmal, &[], &[]);
    cw.pipeline_create(pipe, dialect::MIDGARD, Attr::default(), &blob);

    cw.frame_begin(1, FrameMeta::default());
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
    let px = hal.window_pixels(sid, Some(win)).expect("window_pixels");
    assert_eq!((px.w, px.h, px.rgba.len()), (w, h, (w * h * 4) as usize));
    let expected = [51u8, 128, 204, 255]; // [0.2, 0.5, 0.8, 1.0] -> RGBA8
    assert_eq!(&px.rgba[0..4], &expected, "first framebuffer pixel must match rendered clear");
    let last = ((h - 1) * w + (w - 1)) as usize * 4;
    assert_eq!(&px.rgba[last..last + 4], &expected, "last framebuffer pixel must match rendered clear");
    assert!(px.rgba.iter().any(|&b| b != 0), "framebuffer pixels must be non-zero");

    assert!(hal.close(sid));
    hal.before_exit();
}
