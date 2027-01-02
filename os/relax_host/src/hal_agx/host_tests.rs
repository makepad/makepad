// SPDX-License-Identifier: MIT OR Apache-2.0
use makepad_os_hal_agx::{AgxFramebuffer, AgxScanoutTarget};
use apple_agx::PixelFormat;
use makepad_os_apple_core::apple_trace::{GpuRow, GpuSink};

// These mock displays use the same physical addresses and process-wide
// scanout. Only one can assert the exact pump that acquires or presents it.
static DISPLAY_TEST: Mutex<()> = Mutex::new(());

struct Display {
    trace: Option<GpuSink>,
    buffers: [AgxFramebuffer;3],
    acquired: Option<usize>,
    available: Arc<std::sync::atomic::AtomicBool>,
    presented: Arc<Mutex<Vec<usize>>>,
    released: Arc<Mutex<Vec<usize>>>,
}

impl Display {
    fn new() -> Self {
        Self { trace: None, buffers: std::array::from_fn(|i| AgxFramebuffer {pa: 0x8000_0000 + i as u64*0x800000,
            gpu_va: 0x3000_0000 + i as u64*0x800000, width: 1920, height: 1080, stride: 7680,
            format: PixelFormat::X8R8G8B8Unorm}), acquired: None, available: Default::default(), presented: Default::default(),
            released: Default::default() }
    }
}

impl AgxScanoutTarget for Display {
    fn buffers(&self) -> &[AgxFramebuffer] { &self.buffers }
    fn acquire(&mut self) -> Result<Option<usize>,String> {
        assert!(self.acquired.is_none());
        if !self.available.load(std::sync::atomic::Ordering::Acquire) { return Ok(None); }
        self.acquired = Some(self.presented.lock().unwrap().len()%3);
        Ok(self.acquired)
    }
    fn present(&mut self, i: usize) -> Result<(),String> {
        assert_eq!(self.acquired.take(),Some(i));
        self.presented.lock().unwrap().push(i);
        Ok(())
    }
    fn release(&mut self, i: usize) {
        assert_eq!(self.acquired.take(),Some(i));
        self.released.lock().unwrap().push(i);
    }
}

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

mod mock;
mod web_tests;
use apple_agx::fw::{BootConfig, PerfLevel, ThermalPolicy};
use makepad_hal::{buffers::EventStore, *};
use makepad_os_agx_isa::{AgxDrawBinary, Blend, BlendFactor, BlendOp, ColorTarget, TileFormat, binary::{COMPILER_ABI_VERSION, G16G},
    shader_cache::AgxShaderCache};
use makepad_os_hal_agx::{AgxBackend, AgxDevice, BACKEND_ID, DIALECT};
use makepad_script::{shader_backend::ShaderBackend, shader_ir_draw::{compile_draw_shader_ir_with, IrCompileOptions},
    ScriptMod, ScriptVm, ScriptVmBase, ScriptVmHost};
use std::sync::{Arc, Mutex};

fn register_display(hal: &Hal, peer: &mock::Peer, display: Display, input: impl makepad_os_hal_agx::AgxInputPoller + 'static) {
    let backend = Mutex::new(Some(backend(peer, display).with_input(input)));
    makepad_os_hal_agx::register(hal, move |_| Ok(backend.lock().unwrap().take().unwrap()));
}

/// The production shape: the resident worker turns the queue, no pump does.
fn register_worker(hal: &Hal, peer: &mock::Peer, display: Display) {
    let backend = Mutex::new(Some(backend(peer, display)));
    makepad_os_hal_agx::register(hal, move |ctx| {
        backend.lock().unwrap().take().unwrap().with_worker(ctx.sessions.clone(), ctx.notify.clone())
    });
}

fn backend(peer: &mock::Peer, display: Display) -> AgxBackend<mock::Peer, mock::Peer, mock::Peer, Display> {
    let levels = [PerfLevel::default(), PerfLevel {freq_a_mhz:338,freq_b_mhz:618,core_mv:640,sram_mv:700,
        relative_a:35,relative_b:60,index_a:1,index_b:2}];
    let cfg = BootConfig {revision:0x11,period_ms:4,max_power_mw:10000,base_pstate:1,levels:&levels,
        meta_sw_interrupt:0x3_8101_4248,active_mcc:3,entropy:7,policy:ThermalPolicy::g16_default(4, None)};
    let mut dev = AgxDevice::boot(peer.clone(),peer.clone(),peer.clone(),mock::TT,mock::TT+0x4000,&cfg,2).unwrap();
    if let Some(sink) = display.trace { dev.set_trace_sink(sink); }
    AgxBackend::new(dev,display).unwrap()
}

/// Waits for the worker. The limit only turns a hang into a failure.
fn until(what: &str, mut done: impl FnMut() -> bool) {
    let limit = std::time::Instant::now() + std::time::Duration::from_secs(5);
    while !done() {
        assert!(std::time::Instant::now() < limit, "the worker never reached: {what}");
        std::thread::yield_now();
    }
}

#[test]
fn the_worker_advances_and_presents_while_no_app_pumps() {
    let _display = DISPLAY_TEST.lock().unwrap_or_else(|p| p.into_inner());
    let shaders = shaders();
    let mut peer = mock::Peer::new();
    let display = Display::new();
    display.available.store(true,std::sync::atomic::Ordering::Release);
    let presented = display.presented.clone();
    let hal = Hal::new();
    register_worker(&hal, &peer, display);
    let sid = hal.open(&OpenReq {backend:BACKEND_ID,dpi_hint:1.,..Default::default()}).session;
    let mut w = CmdWriter::new(sid);
    let win = Id::new(0,1);
    let rtt = Id::new(0,1);
    w.window_create(win,window_kind::NORMAL,Id::NONE,[0.,0.,1920.,1080.],false);
    draw_objects(&mut w, &shaders);
    hal.submit(&w.buf());

    // An offscreen pass, then the window pass that samples it. Both publish at once: the
    // window pass waits in the firmware for the offscreen pass's fragment stamp.
    w.clear();
    w.frame_begin(1,Default::default());
    let uni = w.put_uniform(&[0x3f80_0000u32;64]);
    for (target, source) in [(rtt,Id::new(1,1)),(Id::NONE,rtt)] {
        w.pass(Pass {color: [target,Id::NONE,Id::NONE,Id::NONE], depth:Id::NONE,
            load:[pass_load::CLEAR;5], clear:[[0.25,0.5,1.,1.];4], uniforms:uni,..Default::default()});
        let tex = w.put_ids(&[source]);
        w.draw(Draw {pipeline:Id::new(2,1),vb:Id::new(0,1),ib:Id::new(1,1),inst:Inst::buffer(Id::new(2,1),0,1),index:[0,6],
            flags:Draw::BLEND,scissor:[2.,3.,28.,20.],tex,uniforms:[uni;4],ubufs:[Id::NONE;4],..Default::default()});
    }
    w.frame_end(win,target::WINDOW);
    hal.submit(&w.buf());
    let capture = hal.frame_completion(sid).unwrap();
    until("both passes", || peer.kicks() == 2);
    assert!(peer.dependencies(1).is_empty());
    assert_eq!(peer.dependencies(2), [(mock::FRAGMENT_STAMP, 0x100)]);

    // Even with the world held (a stalled window manager inside the HAL), retirement, the
    // display handoff and the encoder's completion all go on.
    hal.with_world(|world| {
        peer.retire(1);
        peer.retire(2);
        // (the encoder waits on a thread of its own: who holds the world waits for nothing)
        let answer = std::thread::scope(|s| s.spawn(|| capture.wait(std::time::Duration::from_secs(5))).join().unwrap());
        assert!(matches!(answer, Some(Ok(None))));
        assert_eq!(*presented.lock().unwrap(), [0]);
        assert_eq!(makepad_os_hal_agx::try_read_presented_surface().map(|s| s.surface.frame), Some(1));
        assert_eq!(world.session(sid).unwrap().last_frame_done, 0);
    });
    // Its stamp is the worker's, from before the state was free.
    let released = makepad_hal::types::clock_ns();
    assert!(hal.await_frame_done(sid, 1, std::time::Duration::from_secs(5)), "FrameDone without a pump");
    assert_eq!(hal.with_world(|w| w.session(sid).unwrap().stats.last_window_frame), 1);

    // The first pump only drains what is already delivered.
    let mut events = EventStore::new(sid,128,8192);
    let mut buf = events.buf();
    let n = hal.pump(0,&mut buf);
    let events: Vec<_> = events.reader(n, buf.arena_len).map(|(_, ev)| ev).collect();
    assert!(events.iter().any(|ev| matches!(ev, HalEvent::FrameDone { frame: 1, present_ns, .. } if *present_ns <= released)));
    assert!(events.iter().any(|ev| matches!(ev, HalEvent::FrameReady { window, .. } if *window == win)));
    hal.before_exit();
    assert_eq!(peer.live_pages(),0);
}

fn shaders() -> Vec<(Vec<u8>, AgxDrawBinary)> {
    // The compiler's Splash conformance programs are private Rust string
    // constants. Compile those same inputs so changes exercise both layers.
    let fixtures = include_str!("../../../platforms/apple/agx_isa/tests/draw.rs");
    let cache = AgxShaderCache::in_memory(COMPILER_ABI_VERSION, G16G.into());
    let mut host = ScriptVmHost::new(0i32, ());
    let mut vm = ScriptVm { host: host.host_context(), bx: Box::new(ScriptVmBase::new()) };
    let programs = ["DRAW_QUAD","DRAW_COLOR","DRAW_TEXT"].map(|name| {
        let marker = format!("const {name}: &str = r#\"");
        let body = fixtures.split_once(&marker).unwrap().1.split_once("\"#;").unwrap().0;
        let src = format!("use mod.pod.*\nuse mod.math.*\nuse mod.shader\n{body}");
        vm.capture_errors();
        let value = vm.eval(ScriptMod::new("", "", "agx.splash", 0, 0, &src, &[]));
        assert!(vm.take_errors().is_empty());
        let output = compile_draw_shader_ir_with(&mut vm, value.as_object().unwrap(),
            &IrCompileOptions::new(ShaderBackend::Metal, false, false, false, false));
        let code = cache.compile_or_lookup(&output, &output.ir, &vm).unwrap();
        let binary = AgxDrawBinary::decode(&code).unwrap();
        (code,binary)
    });
    programs.into()
}

fn draw_objects(w: &mut CmdWriter, shaders: &[(Vec<u8>, AgxDrawBinary)]) {
    let rtt = Id::new(0,1);
    let atlas = Id::new(1,1);
    let vb = Id::new(0,1);
    let ib = Id::new(1,1);
    let inst = Id::new(2,1);
    w.texture_create(rtt,usage::SAMPLED|usage::RENDER_TARGET,format::RGBA8,64,32,[1,1],Default::default());
    w.texture_create(atlas,usage::SAMPLED,format::R8,8,2,[1,1],Default::default());
    w.texture_update_owned(atlas,0,[1,0,2,2],0,vec![10,20,30,40]);
    w.buffer_create(vb,buffer_kind::VERTEX,32,Default::default());
    w.buffer_create(ib,buffer_kind::INDEX,12,Default::default());
    w.buffer_create(inst,buffer_kind::INSTANCE,1024,Default::default());
    w.buffer_update(ib,0,&[0,0,1,0,2,0,2,0,1,0,3,0]);
    w.buffer_update(inst,0,&[0x40;1024]);
    w.buffer_update(vb,0,&[0x3f;32]);
    for (i,(code,bin)) in shaders.iter().enumerate() {
        let desc = PipelineDesc { instance_stride:bin.instance_words,outputs:1,..Default::default() };
        w.pipeline_create(Id::new(i as u32,1),DIALECT,Default::default(),&CmdWriter::pipeline_blob(desc,code,&[],&[]));
    }
}

#[test]
fn draws_record_in_the_storage_of_the_passes_before_them() {
    let mut peer = mock::Peer::new();
    let hal = Hal::new();
    register_display(&hal, &peer, Display::new(), makepad_os_hal_agx::NoAgxInput);
    let sid = hal.open(&OpenReq {backend:BACKEND_ID,dpi_hint:1.,..Default::default()}).session;
    let mut w = CmdWriter::new(sid);
    draw_objects(&mut w, &shaders());
    hal.submit(&w.buf());
    let mut events = EventStore::new(sid,128,8192);
    let mut costs = [0; 4];
    for (n, (cost, draws)) in (1..).zip(costs.iter_mut().zip([33, 33, 1, 33])) {
        w.clear();
        w.frame_begin(n.into(),Default::default());
        let uni = w.put_uniform(&[0x3f80_0000u32;64]);
        w.pass(Pass {color: [Id::new(0,1),Id::NONE,Id::NONE,Id::NONE], depth:Id::NONE,
            load:[pass_load::CLEAR;5], clear:[[0.25,0.5,1.,1.];4], uniforms:uni,..Default::default()});
        for _ in 0..draws {
            let tex = w.put_ids(&[Id::new(1,1)]);
            w.draw(Draw {pipeline:Id::new(2,1),vb:Id::new(0,1),ib:Id::new(1,1),inst:Inst::buffer(Id::new(2,1),0,1),index:[0,6],
                flags:Draw::BLEND,scissor:[2.,3.,28.,20.],tex,uniforms:[uni;4],ubufs:[Id::NONE;4],..Default::default()});
        }
        w.frame_end(Id::new(0,1),target::TEXTURE);
        let cmds = w.buf();
        let before = ALLOCATIONS.get();
        hal.submit(&cmds);
        *cost = ALLOCATIONS.get() - before;
        hal.pump(0, &mut events.buf());
        assert_eq!(peer.kicks(), n);
        peer.retire(n);
        hal.pump(0, &mut events.buf());
    }
    let [_, _, one, many] = costs;
    // The driver returns each draw's two launch stubs in vectors of their own.
    assert!(many <= one + 2 * 32, "32 more draws took {} allocations: {costs:?}", many - one);
    hal.before_exit();
    assert_eq!(peer.live_pages(),0);
}

#[test]
fn independent_targets_publish_at_once_and_a_texture_read_waits_in_the_firmware() {
    static ROWS: Mutex<Vec<GpuRow>> = Mutex::new(Vec::new());
    extern "C" fn sink(epoch: u64, row: &GpuRow) -> u64 {
        if epoch == 42 { ROWS.lock().unwrap().push(*row); }
        42
    }
    let mut peer = mock::Peer::new();
    let hal = Hal::new();
    let mut display = Display::new();
    display.trace = Some(sink);
    register_display(&hal, &peer, display, makepad_os_hal_agx::NoAgxInput);
    let sid = hal.open(&OpenReq {backend:BACKEND_ID,dpi_hint:1.,..Default::default()}).session;
    let mut w = CmdWriter::new(sid);
    let win = Id::new(0,1);
    let [a,b,c] = [Id::new(0,1), Id::new(2,1), Id::new(3,1)];
    w.window_create(win,window_kind::NORMAL,Id::NONE,[0.,0.,1920.,1080.],false);
    draw_objects(&mut w, &shaders());
    for id in [b,c] {
        w.texture_create(id,usage::SAMPLED|usage::RENDER_TARGET,format::RGBA8,64,32,[1,1],Default::default());
    }
    hal.submit(&w.buf());
    let mut events = EventStore::new(sid,128,8192);
    let mut pump = || { hal.pump(0, &mut events.buf()); };
    // One frame of three passes, then the same passes as three frames.
    for base in [0u32, 3] {
        w.clear();
        let split = base == 3;
        if !split { w.frame_begin(u64::from(base+1),Default::default()); }
        let instances = if split { 1 } else { 2 };
        for (i,(out, input)) in [(a, Id::new(1,1)),(b, Id::new(1,1)),(c, b)].into_iter().enumerate() {
            if split { w.frame_begin(u64::from(base+1) + i as u64,Default::default()); }
            let uni = w.put_uniform(&[0x3f80_0000u32;64]);
            w.pass(Pass {color: [out,Id::NONE,Id::NONE,Id::NONE], depth:Id::NONE,
                load:[pass_load::CLEAR;5], clear:[[0.25,0.5,1.,1.];4], uniforms:uni,..Default::default()});
            let tex = w.put_ids(&[input]);
            w.draw(Draw {pipeline:Id::new(2,1),vb:Id::new(0,1),ib:Id::new(1,1),inst:Inst::buffer(Id::new(2,1),0,instances),
                index:[0,6],flags:Draw::BLEND,scissor:[2.,3.,28.,20.],tex,uniforms:[uni;4],ubufs:[Id::NONE;4],..Default::default()});
            if split { w.frame_end(out,target::TEXTURE); }
        }
        if !split {
            w.frame_end(c,target::TEXTURE);
            peer.block_kick(Some(2));
        }
        hal.submit(&w.buf());
        let capture = hal.frame_completion(sid).unwrap();
        if !split {
            // A busy doorbell keeps the next pass on the host queue until it rings.
            let before = peer.drains();
            peer.aux_written();
            pump();
            assert!(peer.drains() > before);
            peer.assert_aux_drained();
            assert_eq!(peer.kicks(), 1);
            assert!(capture.poll().is_none());
            peer.block_kick(None);
            pump();
        }
        assert_eq!(peer.kicks(), base+3, "independent passes need no retirement in between");
        assert!(peer.dependencies(base+1).is_empty());
        assert!(peer.dependencies(base+2).is_empty());
        assert_eq!(peer.dependencies(base+3), [(mock::FRAGMENT_STAMP, (base+2)*0x100)]);
        // Passes retire in any order. The frame completes once all of them have.
        for n in [base+2, base+1] {
            peer.retire(n);
            pump();
            assert!(capture.poll().is_none());
        }
        assert_eq!(ROWS.lock().unwrap().iter().filter(|r| r[0] == 1).count(), base as usize + 2);
        peer.retire(base+3);
        pump();
        assert!(matches!(capture.poll(), Some(Ok(None))));
        let rows = ROWS.lock().unwrap();
        let pass = |n: u32| rows.iter().find(|r| r[0] == 1 && r[1] == u64::from(n)).unwrap();
        let (first, second, third) = (pass(base+1), pass(base+2), pass(base+3));
        assert_eq!(&first[2..6], &[sid as u64, u64::from(base+1), a.index as u64, a.gen as u64]);
        assert_eq!(first[9], 1);
        assert!(first[10..=13].windows(2).all(|pair| pair[0] <= pair[1]));
        // A stage may have completed before submit returned. Only the upper
        // bound is observed after that return.
        for r in [first, second, third] {
            for lane in [14,16] {
                assert!(r[12] <= r[lane] && r[lane] <= r[lane+1], "{r:?}");
                assert!(r[13] <= r[lane+1] && r[lane+1] <= r[18], "{r:?}");
            }
        }
        for n in base+1..=base+3 {
            let batch = rows.iter().find(|r| r[0] == 6 && r[1] == u64::from(n)).unwrap();
            assert_eq!(&batch[2..4], &[u64::from(n), 1]);
            assert_eq!(batch[5], 0);
            assert_eq!(batch[6], u64::from(n == 2), "only the pass behind the busy doorbell is deferred");
        }
        let draw = rows.iter().find(|r| r[0] == 2 && r[1] == first[1]).unwrap();
        assert_eq!(&draw[5..7], &[instances as u64,6]);
        if split { assert_eq!(second[3], first[3]+1); }
        for i in [0,1] {
            assert!(rows.iter().any(|r| r[0] == 3 && r[1] == draw[11+i] && r[2] == i as u64 && r[7] > 0));
        }
        assert!(rows.iter().any(|r| r[0] == 5 && r[1] == third[1] && r[5] == b.index as u64));
    }
    hal.before_exit();
    assert_eq!(peer.live_pages(),0);
}

#[test]
fn splash_frame_samples_its_offscreen_pass_through_a_firmware_wait_and_presents_once_retired() {
    let _display = DISPLAY_TEST.lock().unwrap_or_else(|p| p.into_inner());
    let shaders = shaders();
    let mut peer = mock::Peer::new();
    let display = Display::new();
    let presented = display.presented.clone();
    let available = display.available.clone();
    let hal = Hal::new();
    register_display(&hal, &peer, display, makepad_os_hal_agx::NoAgxInput);
    let info = hal.open(&OpenReq {backend:BACKEND_ID,dpi_hint:1.,..Default::default()});
    assert_eq!(info.dialect,DIALECT);
    let sid = info.session;
    let mut w = CmdWriter::new(sid);
    let win = Id::new(0,1);
    let rtt = Id::new(0,1);
    let atlas = Id::new(1,1);
    let vb = Id::new(0,1);
    let ib = Id::new(1,1);
    let inst = Id::new(2,1);
    w.window_create(win,window_kind::NORMAL,Id::NONE,[0.,0.,1920.,1080.],false);
    draw_objects(&mut w, &shaders);
    hal.submit(&w.buf());
    let binaries: Vec<_> = shaders.into_iter().map(|(_,b)| b).collect();
    let mut events = EventStore::new(sid,128,8192);
    let mut pump = || { hal.pump(0,&mut events.buf()); };
    let mut rtt_va = 0;
    for frame in 1..=3u32 {
        available.store(false,std::sync::atomic::Ordering::Release);
        w.clear();
        w.frame_begin(frame.into(),Default::default());
        let block = [0x3f80_0000u32;64];
        let uni = w.put_uniform(&block);
        for (window,range) in [(false,0..3),(true,2..3)] {
            w.pass(Pass {color: [if window {Id::NONE} else {rtt},Id::NONE,Id::NONE,Id::NONE], depth:Id::NONE,
                load:[pass_load::CLEAR;5], clear:[[0.25,0.5,1.,1.];4], uniforms:uni,..Default::default()});
            for i in range {
                let tex = if i==2 {w.put_ids(&[if window {rtt} else {atlas}])} else {Default::default()};
                w.draw(Draw {pipeline:Id::new(i,1),vb,ib,inst:Inst::buffer(inst,0,2),index:[0,6],
                    flags:Draw::BLEND,scissor:[2.,3.,28.,20.],tex,uniforms:[uni;4],ubufs:[Id::NONE;4],..Default::default()});
            }
        }
        w.frame_end(win,target::WINDOW);
        hal.submit(&w.buf());
        let (offscreen, window) = (2*frame-1, 2*frame);
        assert_eq!(peer.kicks(),offscreen,"the window pass waits for a scanout buffer");
        peer.inspect(offscreen, &binaries, None, &mut rtt_va);
        if frame == 1 {
            // A scanout buffer before the offscreen pass retired: the firmware orders the two.
            available.store(true,std::sync::atomic::Ordering::Release);
            pump();
            assert_eq!(peer.dependencies(window), [(mock::FRAGMENT_STAMP, offscreen*0x100)]);
            peer.retire(offscreen);
            pump();
        } else {
            peer.retire(offscreen);
            pump();
            assert_eq!(peer.kicks(),offscreen,"submitted before scanout became available");
            available.store(true,std::sync::atomic::Ordering::Release);
            pump();
            assert!(peer.dependencies(window).is_empty(), "a retired producer needs no firmware wait");
        }
        assert_eq!(peer.kicks(),window);
        peer.inspect(window, &binaries[2..], Some(frame-1), &mut rtt_va);
        peer.aux_written();
        peer.retire_lane(window, 0);
        peer.retire_lane(window, 1);
        pump();
        peer.assert_aux_drained();
        assert_eq!(presented.lock().unwrap().len(),frame as usize-1,"shared notifier still outstanding");
        peer.notify(window);
        peer.hold_retirement_fields(window, || {
            pump();
            assert_eq!(presented.lock().unwrap().len(),frame as usize-1,"presented an unfinished pass");
            assert_eq!(hal.with_world(|w| w.session(sid).unwrap().last_frame_done),u64::from(frame-1));
        });
        pump();
        assert_eq!(presented.lock().unwrap().len(),frame as usize);
        assert_eq!(hal.with_world(|w| w.session(sid).unwrap().last_frame_done),u64::from(frame));
        assert_eq!(hal.with_world(|w| w.session(sid).unwrap().stats.last_window_frame),u64::from(frame));
    }
    assert_eq!(*presented.lock().unwrap(),[0,1,2]);
    let live_pages = peer.live_pages();
    w.clear();
    w.texture_create(Id::new(atlas.index,2),usage::SAMPLED,format::R8,8,2,[1,1],Default::default());
    w.buffer_create(Id::new(vb.index,2),buffer_kind::VERTEX,32,Default::default());
    let desc = PipelineDesc { instance_stride:binaries[2].instance_words,outputs:1,..Default::default() };
    w.pipeline_create(Id::new(2,2),DIALECT,Default::default(),&CmdWriter::pipeline_blob(desc,&binaries[2].encode().unwrap(),&[],&[]));
    hal.submit(&w.buf());
    assert_eq!(peer.live_pages(),live_pages,"replaced generations retained physical pages");
    hal.before_exit();
    assert_eq!(peer.live_pages(),0);
}

#[test]
fn parent_composites_a_child_frame_behind_a_firmware_wait_on_its_pass() {
    let _display = DISPLAY_TEST.lock().unwrap_or_else(|p| p.into_inner());
    use std::sync::atomic::{AtomicU64, Ordering};
    static TIMINGS: AtomicU64 = AtomicU64::new(0);
    makepad_os_hal_agx::on_frame_timing(|sample| {
        assert!(sample.gpu_ns > 0);
        assert!(sample.begin_age_ns >= sample.submit_age_ns);
        assert!(sample.submit_age_ns >= sample.done_age_ns);
        TIMINGS.fetch_add(1, Ordering::Relaxed);
    });
    struct Host(Mutex<Option<DomainLaunch>>);
    impl DomainHost for Host {
        fn start(&self, launch: DomainLaunch) -> Result<(), String> {
            *self.0.lock().unwrap() = Some(launch);
            Ok(())
        }
        fn stop(&self, _: u32, _: u32) {}
        fn relaunch(&self, launch: DomainLaunch) -> Result<(), String> { self.start(launch) }
    }
    let display = Display::new();
    display.available.store(true, std::sync::atomic::Ordering::Release);
    let presented = display.presented.clone();
    let mut peer = mock::Peer::new();
    let hal = Hal::global();
    register_display(hal, &peer, display, makepad_os_hal_agx::NoAgxInput);
    let host = Arc::new(Host(Mutex::new(None)));
    hal.set_domain_host(host.clone());
    let req = OpenReq { backend: BACKEND_ID, dpi_hint: 1., ..Default::default() };
    let wm = with_caps(Caps { privileged: true }, || hal_open(&req));
    assert_ne!(wm.flags & info_flags::PRIVILEGED, 0);
    let win = Id::new(0,1);
    let shaders = shaders();
    let mut parent = CmdWriter::new(wm.session);
    parent.window_create(win, window_kind::NORMAL, Id::NONE, [0.,0.,1920.,1080.], false);
    draw_objects(&mut parent, &shaders);
    parent.str_def(1, b"makepad-app-browser");
    parent.domain_start(7, 1, 0);
    hal.submit(&parent.buf());
    let launch = host.0.lock().unwrap().take().unwrap();
    assert_eq!((launch.parent, launch.app.as_str()), (wm.session, "makepad-app-browser"));
    let child_id = launch.domain;
    let child = std::thread::spawn(move || with_launch(&launch, || hal_open(&OpenReq {
        flags: open_flags::OFFSCREEN_WINDOWS, ..req
    }))).join().unwrap();
    assert_eq!(child.session, child_id);
    assert_eq!(child.flags & (info_flags::EMBEDDED | info_flags::PRIVILEGED | info_flags::DIRECT_DISPLAY), info_flags::EMBEDDED);
    let mut app = CmdWriter::new(child.session);
    app.window_create(win, window_kind::NORMAL, Id::NONE, [0.,0.,64.,32.], false);
    hal.submit(&app.buf());
    let mut child_events = EventStore::new(child.session, 32, 4096);
    let mut buf = child_events.buf();
    let n = hal.pump(0, &mut buf);
    assert!(child_events.reader(n, buf.arena_len).any(|(_, ev)| matches!(ev, HalEvent::FrameReady { window, .. } if window == win)));
    let mut events = EventStore::new(wm.session, 64, 4096);
    let mut buf = events.buf();
    let n = hal.pump(0, &mut buf);
    let alias = events.reader(n, buf.arena_len).find_map(|(_, ev)| match ev {
        HalEvent::ChildWindow { child: id, window, texture, w: 64, h: 32, .. }
            if id == child.session && window == win => Some(texture),
        _ => None,
    }).expect("child window announced at its own size");

    app.clear();
    app.frame_begin(1, Default::default());
    let pass = Pass { color: [Id::NONE;4], depth: Id::NONE, load: [pass_load::CLEAR;5],
        clear: [[0.25,0.5,1.,1.];4], ..Default::default() };
    app.pass(pass);
    app.frame_end(win, target::WINDOW);
    hal.submit(&app.buf());
    assert_eq!(peer.kicks(), 1);
    parent.clear();
    parent.frame_begin(1, Default::default());
    let uni = parent.put_uniform(&[0x3f80_0000u32;64]);
    parent.pass(Pass { uniforms: uni, ..pass });
    let tex = parent.put_ids(&[alias]);
    parent.draw(Draw { pipeline: Id::new(2,1), vb: Id::new(0,1), ib: Id::new(1,1),
        inst: Inst::buffer(Id::new(2,1),0,2), index: [0,6], flags: Draw::BLEND, scissor: [2.,3.,28.,20.],
        tex, uniforms: [uni;4], ubufs: [Id::NONE;4], ..Default::default() });
    parent.frame_end(win, target::WINDOW);
    hal.submit(&parent.buf());
    // Before the child's first frame completes, the alias stands for the target it draws: the
    // parent's pass publishes at once and waits in the firmware for the child's pass.
    assert_eq!(peer.kicks(), 2);
    assert_eq!(peer.dependencies(2), [(mock::FRAGMENT_STAMP, 0x100)]);
    let completion = hal.frame_completion(wm.session).unwrap();
    let mut child_address = 0;
    peer.inspect(1, &[], None, &mut child_address);
    let first_image = child_address;
    peer.inspect(2, std::slice::from_ref(&shaders[2].1), Some(0), &mut child_address);
    peer.retire(1);
    let mut buf = events.buf();
    let n = hal.pump(0, &mut buf);
    assert!(events.reader(n, buf.arena_len).any(|(_, ev)| matches!(ev, HalEvent::ChildFrame { child: id, texture, frame: 1, .. }
        if id == child.session && texture == alias)));
    assert!(presented.lock().unwrap().is_empty());
    assert!(completion.poll().is_none());
    peer.retire(2);
    hal.pump(0, &mut events.buf());
    assert_eq!(*presented.lock().unwrap(), [0]);
    assert!(matches!(completion.poll(), Some(Ok(None))));

    app.clear();
    app.frame_begin(2, Default::default());
    app.pass(pass);
    app.frame_end(win, target::WINDOW);
    hal.submit(&app.buf());
    assert_eq!(peer.kicks(), 3);
    parent.clear();
    parent.child_geom(win, child.session, [96.,48.], 1.);
    hal.submit(&parent.buf());
    app.clear();
    app.frame_begin(3, Default::default());
    app.pass(pass);
    app.frame_end(win, target::WINDOW);
    hal.submit(&app.buf());
    // Frames 2 and 3 draw ring targets the parent is not sampling: no waits.
    assert_eq!(peer.kicks(), 4);
    assert!(peer.dependencies(3).is_empty() && peer.dependencies(4).is_empty());
    peer.inspect(3, &[], None, &mut child_address);
    assert_ne!(child_address, first_image, "the child draws an image the parent is not sampling");
    peer.retire(3);
    let mut buf = events.buf();
    let n = hal.pump(0, &mut buf);
    assert!(events.reader(n, buf.arena_len).any(|(_, ev)| matches!(ev, HalEvent::ChildFrame { frame: 2, .. })));
    assert!(!events.reader(n, buf.arena_len).any(|(_, ev)| matches!(ev, HalEvent::ChildWindow { .. })),
        "the parent keeps the old size until the first frame at the new size completes");
    peer.retire(4);
    let mut buf = events.buf();
    let n = hal.pump(0, &mut buf);
    let resized = events.reader(n, buf.arena_len).find_map(|(_, ev)| match ev {
        HalEvent::ChildWindow { texture, w: 96, h: 48, .. } => Some(texture),
        _ => None,
    }).expect("the new size shows with its first frame");
    assert_eq!(resized, alias, "a resize keeps the alias");
    assert!(events.reader(n, buf.arena_len).any(|(_, ev)| matches!(ev, HalEvent::ChildFrame { texture, frame: 3, .. } if texture == resized)));
    assert_eq!(*presented.lock().unwrap(), [0]);

    // Hold both child passes across several display beats: the window image does not read
    // the scratch texture, so they publish together while the compositor keeps its beat.
    let scratch = Id::new(4,1);
    app.clear();
    app.texture_create(scratch,usage::SAMPLED|usage::RENDER_TARGET,format::RGBA8,64,32,[1,1],Default::default());
    app.frame_begin(4, Default::default());
    app.pass(Pass { color: [scratch,Id::NONE,Id::NONE,Id::NONE], ..pass });
    app.pass(pass);
    app.frame_end(win, target::WINDOW);
    hal.submit(&app.buf());
    assert_eq!(peer.kicks(), 6);
    assert!(peer.dependencies(5).is_empty() && peer.dependencies(6).is_empty());
    let previous = hal.frame_completion(wm.session).unwrap();
    assert!(matches!(previous.poll(), Some(Ok(None))));
    let ask = || {
        let mut asked = CmdWriter::new(wm.session);
        asked.frame_request(win);
        hal.submit(&asked.buf());
    };
    for _ in 0..3 {
        ask();
        hal.clock_advance(20_000_000);
        let mut buf = events.buf();
        let n = hal.pump(0, &mut buf);
        assert!(events.reader(n, buf.arena_len).any(|(_, ev)| matches!(ev, HalEvent::FrameReady { window, .. } if window == win)));
        assert!(!events.reader(n, buf.arena_len).any(|(_, ev)| matches!(ev, HalEvent::ChildFrame { .. })));
        assert_eq!(peer.kicks(), 6);
    }
    parent.clear();
    parent.frame_begin(2, Default::default());
    let uni = parent.put_uniform(&[0x3f80_0000u32;64]);
    parent.pass(Pass { uniforms: uni, ..pass });
    let tex = parent.put_ids(&[resized]);
    parent.draw(Draw { pipeline: Id::new(2,1), vb: Id::new(0,1), ib: Id::new(1,1),
        inst: Inst::buffer(Id::new(2,1),0,2), index: [0,6], flags: Draw::BLEND, scissor: [2.,3.,28.,20.],
        tex, uniforms: [uni;4], ubufs: [Id::NONE;4], ..Default::default() });
    parent.frame_end(win, target::WINDOW);
    hal.submit(&parent.buf());
    // The compositor samples the child's newest completed frame while frame 4 is in flight:
    // nothing to wait for.
    assert_eq!(peer.kicks(), 7);
    assert!(peer.dependencies(7).is_empty());
    let capture = hal.frame_completion(wm.session).unwrap();
    let child_done = hal.frame_completion(child.session).unwrap();
    ask();
    hal.clock_advance(20_000_000);
    let mut buf = events.buf();
    let n = hal.pump(0, &mut buf);
    assert!(events.reader(n, buf.arena_len).any(|(_, ev)| matches!(ev, HalEvent::FrameReady { window, .. } if window == win)));
    assert!(capture.poll().is_none());
    for kick in [5, 6, 7] {
        peer.retire(kick);
        let mut buf = events.buf();
        let n = hal.pump(0, &mut buf);
        let published = events.reader(n, buf.arena_len).any(|(_, ev)| {
            matches!(ev, HalEvent::ChildFrame { texture, frame: 4, .. } if texture == resized)
        });
        assert_eq!(published, kick == 6);
        assert_eq!(presented.lock().unwrap().len(), if kick == 7 { 2 } else { 1 });
        assert_eq!(TIMINGS.load(Ordering::Relaxed), if kick == 7 { 2 } else { 1 });
        assert_eq!(matches!(capture.poll(), Some(Ok(None))), kick == 7);
        // A completion waits for every pass published before it, the compositor's included.
        assert_eq!(matches!(child_done.poll(), Some(Ok(None))), kick == 7);
    }

    let reopened = Id::new(win.index, win.gen + 1);
    app.clear();
    app.window_close(win);
    app.window_create(reopened, window_kind::NORMAL, Id::NONE, [0.,0.,80.,40.], false);
    hal.submit(&app.buf());
    let mut buf = events.buf();
    let n = hal.pump(0, &mut buf);
    assert!(events.reader(n, buf.arena_len).any(|(_, ev)| matches!(ev, HalEvent::ChildWindow { window, w: 80, h: 40, .. } if window == reopened)));
    hal.before_exit();
    assert_eq!(peer.live_pages(), 0);
}

#[test]
fn direct_display_window_snaps_to_scanout_fullscreen() {
    let peer = mock::Peer::new();
    use makepad_os_hal_agx::{AgxInputEvent, AgxInputPoller};
    struct Input(Vec<AgxInputEvent>);
    impl AgxInputPoller for Input {
        fn poll_events(&mut self, out: &mut [AgxInputEvent]) -> usize {
            let count = self.0.len().min(out.len());
            out[..count].copy_from_slice(&self.0[..count]);
            self.0.drain(..count);
            count
        }
    }
    // Switch from an absolute remote pointer to a physical trackpad at 2x.
    let input = Input([(3,0,3200),(3,1,2240),(0,0,0),(1,0x110,1),(1,0x110,0),
        (1,0x111,1),(1,0x112,1),(2,0,14),(2,1,-7),(1,0x110,1),(1,0x110,0),(0,0,0),
        (2,11,30),(2,8,1),(0,0,0),(2,8,-1),(0,0,0),
        (1,125,1),(1,42,1),(1,48,1)].map(|(event_type,code,value)|
        AgxInputEvent {event_type,code,value}).to_vec());
    let mut display = Display::new();
    for (i, fb) in display.buffers.iter_mut().enumerate() {
        fb.width = 3840;
        fb.height = 2400;
        fb.stride = fb.width * 4;
        fb.pa = 0x8000_0000 + i as u64 * 0x400_0000;
        fb.gpu_va = 0x3000_0000 + i as u64 * 0x400_0000;
    }
    let hal = Hal::new();
    register_display(&hal, &peer, display, input);
    let info = hal.open(&OpenReq {backend:BACKEND_ID,dpi_hint:1.,..Default::default()});
    let sid = info.session;
    let mut w = CmdWriter::new(sid);
    let main_win = Id::new(0,1);
    let popup_win = Id::new(1,1);
    // The scanout owns the geometry. Input uses the same native points as the dock.
    w.window_create(main_win, window_kind::NORMAL, Id::NONE, [f32::NAN, f32::NAN, 1400., 900.], false);
    w.window_create(popup_win, window_kind::POPUP, main_win, [100., 50., 300., 200.], false);
    hal.submit(&w.buf());
    // An embedded app can pump first while physical input is waiting for its compositor.
    let child = hal.open_domain(&OpenReq { backend: BACKEND_ID, parent: sid, ..Default::default() }, Caps::default());
    assert_ne!(child.session, 0);
    let mut child_events = EventStore::new(child.session, 32, 4096);
    hal.pump(0, &mut child_events.buf());
    let mut events = EventStore::new(sid, 64, 4096);
    let mut buf = events.buf();
    let n = hal.pump(0, &mut buf);
    let arena_len = buf.arena_len;
    let mut main_geom = None;
    let mut popup_geom = None;
    for (_, ev) in events.reader(n, arena_len) {
        if let HalEvent::Geom { window, x, y, w, h, dpi, state } = ev {
            if window == main_win { main_geom = Some((x, y, w, h, dpi, state)); }
            if window == popup_win { popup_geom = Some((x, y, w, h, dpi, state)); }
        }
    }
    let mut buttons = Vec::new();
    let mut keys = Vec::new();
    let mut scrolls = Vec::new();
    let mut moved = false;
    for (_, ev) in events.reader(n, arena_len) {
        match ev {
            HalEvent::MouseMove { window, x, y, .. } if (x, y) == (1614., 1113.) => {
                assert_eq!(window, main_win);
                moved = true;
            }
            HalEvent::MouseDown { window, x, y, button, .. } | HalEvent::MouseUp { window, x, y, button, .. } => {
                if buttons.len() < 4 {
                    assert_eq!((window, x, y), (main_win, 1600., 1120.));
                } else {
                    assert!(moved, "deliver relative movement before the same-report click");
                    assert_eq!((window, x, y), (main_win, 1614., 1113.));
                }
                buttons.push((matches!(ev, HalEvent::MouseDown { .. }), button));
            }
            HalEvent::Scroll { window, x, y, dy, precise, .. } => {
                assert_eq!((window, x, y), (main_win, 1614., 1113.));
                scrolls.push((dy, precise));
            }
            HalEvent::KeyDown { key, mods, .. } => keys.push((key, mods)),
            _ => {}
        }
    }
    assert_eq!(buttons, [(true,1),(false,1),(true,2),(true,4),(true,1),(false,1)]);
    assert_eq!(scrolls, [(8., true),(-32., false)]);
    // Makepad key ordinals for Logo+Shift+B, the browser shortcut.
    let shortcut = input::MOD_LOGO | input::MOD_SHIFT;
    assert_eq!(keys, [(55,input::MOD_LOGO),(54,shortcut),(46,shortcut)]);
    assert_eq!(main_geom, Some((0.0, 0.0, 1920.0, 1200.0, 2.0, window_state::FULLSCREEN)));
    assert_eq!(popup_geom, Some((100.0, 50.0, 300.0, 200.0, 1.0, window_state::RESTORE)));
    // Subsequent resize requests on the direct-display primary window remain locked to the scanout size.
    w.clear();
    w.window_geom(main_win, [10., 20., 800., 600.]);
    hal.submit(&w.buf());
    let mut buf = events.buf();
    let n = hal.pump(0, &mut buf);
    let arena_len = buf.arena_len;
    let mut resized = None;
    for (_, ev) in events.reader(n, arena_len) {
        if let HalEvent::Geom { window, x, y, w, h, dpi, state } = ev {
            if window == main_win { resized = Some((x, y, w, h, dpi, state)); }
        }
    }
    assert_eq!(resized, Some((0.0, 0.0, 1920.0, 1200.0, 2.0, window_state::FULLSCREEN)));
    hal.before_exit();
}

#[test]
fn ui_busy_probe_tracks_activity_and_settles_idle() {
    makepad_os_hal_agx::note_ui_activity();
    assert!(makepad_os_hal_agx::is_ui_busy(), "activity marks UI busy immediately");
    // Sibling tests in this binary also submit frames on the shared backend; allow them to finish
    // and confirm the 100 ms quiet window then settles back to idle.
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(2);
    while makepad_os_hal_agx::is_ui_busy() {
        assert!(
            std::time::Instant::now() < deadline,
            "UI did not settle idle after quiet window"
        );
        std::thread::sleep(std::time::Duration::from_millis(20));
    }
    makepad_os_hal_agx::note_ui_activity();
    assert!(makepad_os_hal_agx::is_ui_busy(), "subsequent activity re-arms UI busy state");
}

#[test]
fn cpu_writes_wait_for_the_passes_that_read_them_while_frames_overlap() {
    let _display = DISPLAY_TEST.lock().unwrap_or_else(|p| p.into_inner());
    let shaders = shaders();
    let mut peer = mock::Peer::new();
    let display = Display::new();
    display.available.store(true,std::sync::atomic::Ordering::Release);
    let presented = display.presented.clone();
    let hal = Hal::new();
    register_display(&hal, &peer, display, makepad_os_hal_agx::NoAgxInput);
    let sid = hal.open(&OpenReq {backend:BACKEND_ID,dpi_hint:1.,..Default::default()}).session;
    let mut w = CmdWriter::new(sid);
    let (win, rtt, atlas, inst) = (Id::new(0,1), Id::new(0,1), Id::new(1,1), Id::new(2,1));
    w.window_create(win,window_kind::NORMAL,Id::NONE,[0.,0.,1920.,1080.],false);
    draw_objects(&mut w, &shaders);
    hal.submit(&w.buf());
    let mut events = EventStore::new(sid,128,8192);
    let mut pump = || { hal.pump(0,&mut events.buf()); };
    let frame = |w: &mut CmdWriter, n: u64| {
        w.clear();
        w.frame_begin(n,Default::default());
        let uni = w.put_uniform(&[0x3f80_0000u32;64]);
        for (target, source) in [(rtt,atlas),(Id::NONE,rtt)] {
            w.pass(Pass {color: [target,Id::NONE,Id::NONE,Id::NONE], depth:Id::NONE,
                load:[pass_load::CLEAR;5], clear:[[0.25,0.5,1.,1.];4], uniforms:uni,..Default::default()});
            let tex = w.put_ids(&[source]);
            w.draw(Draw {pipeline:Id::new(2,1),vb:Id::new(0,1),ib:Id::new(1,1),inst:Inst::buffer(inst,0,1),index:[0,6],
                flags:Draw::BLEND,scissor:[2.,3.,28.,20.],tex,uniforms:[uni;4],ubufs:[Id::NONE;4],..Default::default()});
        }
        w.frame_end(win,target::WINDOW);
    };
    frame(&mut w, 1);
    hal.submit(&w.buf());
    assert_eq!(peer.kicks(), 2);
    assert_eq!(peer.dependencies(2), [(mock::FRAGMENT_STAMP, 0x100)]);
    let texel = peer.first_texture(1);
    assert_eq!(peer.bytes(texel, 3), [0, 10, 20]);

    // The atlas update waits for the pass that samples it, and the next frame queues behind it.
    w.clear();
    w.texture_update_owned(atlas,0,[0,0,1,1],0,vec![27]);
    hal.submit(&w.buf());
    frame(&mut w, 2);
    hal.submit(&w.buf());
    assert_eq!(peer.bytes(texel, 2), [0, 10], "a CPU write landed under a pass that reads it");
    assert_eq!(peer.kicks(), 2);
    peer.retire(1);
    pump();
    assert_eq!(peer.bytes(texel, 2), [27, 10]);
    // Frame 2's offscreen pass overwrites what frame 1's window pass still samples: it waits in
    // the firmware. Its window pass waits for frame 1 to present.
    assert_eq!(peer.kicks(), 3);
    assert_eq!(peer.dependencies(3), [(mock::FRAGMENT_STAMP, 0x200)]);
    assert!(presented.lock().unwrap().is_empty());
    peer.retire(2);
    pump();
    assert_eq!(*presented.lock().unwrap(), [0]);
    assert_eq!(peer.kicks(), 4);
    assert_eq!(peer.dependencies(4), [(mock::FRAGMENT_STAMP, 0x300)]);
    peer.retire(3);
    peer.retire(4);
    pump();
    assert_eq!(*presented.lock().unwrap(), [0, 1]);
    assert_eq!(hal.with_world(|w| w.session(sid).unwrap().last_frame_done), 2);
    hal.before_exit();
    assert_eq!(peer.live_pages(),0);
}

#[test]
fn a_draw_samples_what_a_copy_before_it_wrote() {
    let _display = DISPLAY_TEST.lock().unwrap_or_else(|p| p.into_inner());
    let mut peer = mock::Peer::new();
    let hal = Hal::new();
    register_display(&hal, &peer, Display::new(), makepad_os_hal_agx::NoAgxInput);
    let sid = hal.open(&OpenReq {backend:BACKEND_ID,dpi_hint:1.,..Default::default()}).session;
    let mut w = CmdWriter::new(sid);
    let (rtt, atlas, copied) = (Id::new(0,1), Id::new(1,1), Id::new(5,1));
    draw_objects(&mut w, &shaders());
    w.texture_create(copied,usage::SAMPLED,format::R8,8,2,[1,1],Default::default());
    w.texture_copy_params(atlas, copied, TextureCopyParams { src_mip: 0, src_layer: 0, src_origin: [1,0,0],
        dst_mip: 0, dst_layer: 0, dst_origin: [5,0,0], extent: [2,2,1] });
    w.frame_begin(1,Default::default());
    let uni = w.put_uniform(&[0x3f80_0000u32;64]);
    w.pass(Pass {color: [rtt,Id::NONE,Id::NONE,Id::NONE], depth:Id::NONE,
        load:[pass_load::CLEAR;5], clear:[[0.25,0.5,1.,1.];4], uniforms:uni,..Default::default()});
    let tex = w.put_ids(&[copied]);
    w.draw(Draw {pipeline:Id::new(2,1),vb:Id::new(0,1),ib:Id::new(1,1),inst:Inst::buffer(Id::new(2,1),0,1),index:[0,6],
        flags:Draw::BLEND,scissor:[2.,3.,28.,20.],tex,uniforms:[uni;4],ubufs:[Id::NONE;4],..Default::default()});
    w.frame_end(rtt,target::TEXTURE);
    hal.submit(&w.buf());
    assert_eq!(peer.kicks(), 1);
    let texels = peer.first_texture(1);
    assert_eq!([peer.bytes(texels, 8), peer.bytes(texels + 16, 8)], [[0,0,0,0,0,10,20,0], [0,0,0,0,0,30,40,0]]);
    assert_eq!(hal.with_world(|w| w.session(sid).unwrap().stats.bad_args), 0);
    peer.retire(1);
    hal.before_exit();
    assert_eq!(peer.live_pages(),0);
}

#[test]
fn wide_targets_and_render_state_blends_draw_through_export_variants() {
    let shaders = shaders();
    let mut peer = mock::Peer::new();
    let hal = Hal::new();
    register_display(&hal, &peer, Display::new(), makepad_os_hal_agx::NoAgxInput);
    let sid = hal.open(&OpenReq {backend:BACKEND_ID,dpi_hint:1.,..Default::default()}).session;
    let mut w = CmdWriter::new(sid);
    let (rtt, half, float, rg, min) = (Id::new(0,1), Id::new(5,1), Id::new(6,1), Id::new(7,1), Id::new(3,1));
    draw_objects(&mut w, &shaders);
    w.texture_create(half,usage::SAMPLED|usage::RENDER_TARGET,format::RGBA16F,64,32,[1,1],Default::default());
    w.texture_create(float,usage::SAMPLED|usage::RENDER_TARGET,format::RGBA32F,64,32,[1,1],Default::default());
    w.texture_create(rg,usage::SAMPLED,format::RG8,4,2,[1,1],Default::default());
    w.texture_update_owned(rg,0,[0,0,4,2],0,(1..=16).collect());
    // A min blend that keeps the destination's alpha.
    let state = RenderStateDesc { blend_enable: [1; 8], blend_params: [[1, 1, 3, 1, 1, 3]; 8], color_write_mask: [0x7; 8],
        ..Default::default() };
    let (code, bin) = &shaders[2];
    let desc = PipelineDesc { instance_stride:bin.instance_words,outputs:1,..Default::default() };
    w.pipeline_create(min,DIALECT,Default::default(),&CmdWriter::pipeline_blob_with_state(desc,code,&[],&[],&state));
    hal.submit(&w.buf());
    w.clear();
    w.frame_begin(1,Default::default());
    let uni = w.put_uniform(&[0x3f80_0000u32;64]);
    for (target, pipeline, source, flags) in [(half,Id::new(2,1),rg,Draw::BLEND),(float,Id::new(2,1),Id::new(1,1),0),(rtt,min,rg,0)] {
        w.pass(Pass {color: [target,Id::NONE,Id::NONE,Id::NONE], depth:Id::NONE,
            load:[pass_load::CLEAR;5], clear:[[0.25,0.5,1.,1.];4], uniforms:uni,..Default::default()});
        let tex = w.put_ids(&[source]);
        w.draw(Draw {pipeline,vb:Id::new(0,1),ib:Id::new(1,1),inst:Inst::buffer(Id::new(2,1),0,1),index:[0,6],
            flags,scissor:[2.,3.,28.,20.],tex,uniforms:[uni;4],ubufs:[Id::NONE;4],..Default::default()});
    }
    w.frame_end(rtt,target::TEXTURE);
    hal.submit(&w.buf());
    assert_eq!(peer.kicks(), 3);
    // RG8 keeps two bytes per texel, rows 16 bytes apart.
    let texel = peer.first_texture(1);
    assert_eq!((peer.bytes(texel, 8), peer.bytes(texel + 16, 8)), ((1..=8).collect(), (9..=16).collect()));
    let blends = [
        (1, TileFormat::F16x4, Some(Blend::PREMULTIPLIED), 0xf),
        (2, TileFormat::F32x4, None, 0xf),
        (3, TileFormat::Unorm8, Some(Blend::uniform(BlendFactor::One, BlendFactor::One, BlendOp::Min)), 0x7),
    ];
    for (n, format, blend, write_mask) in blends {
        let variant = bin.fragment_variant(&[ColorTarget { format, blend, write_mask }]).unwrap().expect("a variant");
        assert_ne!(variant, bin.fragment.code);
        assert_eq!(peer.first_fragment(n, variant.len()), variant, "submission {n}");
    }
    for n in 1..=3 { peer.retire(n); }
    w.clear();
    w.pipeline_destroy(min);
    hal.submit(&w.buf());
    hal.before_exit();
    assert_eq!(peer.live_pages(),0);
}

#[test]
fn a_firmware_fault_hands_back_the_scanout_and_fails_later_completions() {
    let _display = DISPLAY_TEST.lock().unwrap_or_else(|p| p.into_inner());
    let mut peer = mock::Peer::new();
    let display = Display::new();
    display.available.store(true,std::sync::atomic::Ordering::Release);
    let (presented, released) = (display.presented.clone(), display.released.clone());
    let hal = Hal::new();
    register_display(&hal, &peer, display, makepad_os_hal_agx::NoAgxInput);
    let sid = hal.open(&OpenReq {backend:BACKEND_ID,dpi_hint:1.,..Default::default()}).session;
    let mut w = CmdWriter::new(sid);
    let win = Id::new(0,1);
    w.window_create(win,window_kind::NORMAL,Id::NONE,[0.,0.,1920.,1080.],false);
    hal.submit(&w.buf());
    let mut events = EventStore::new(sid,128,8192);
    let mut pump = || { hal.pump(0,&mut events.buf()); };
    let frame = |w: &mut CmdWriter, n: u64| {
        w.clear();
        w.frame_begin(n,Default::default());
        w.pass(Pass {color: [Id::NONE;4], depth:Id::NONE, load:[pass_load::CLEAR;5], clear:[[0.25,0.5,1.,1.];4],
            ..Default::default()});
        w.frame_end(win,target::WINDOW);
    };
    peer.fail_kick(Some(2));
    frame(&mut w, 1);
    hal.submit(&w.buf());
    frame(&mut w, 2);
    hal.submit(&w.buf());
    assert_eq!(peer.kicks(), 1, "frame 2 waits for frame 1 to present");
    let waiting = hal.frame_completion(sid).unwrap();
    // Frame 2 draws the next scanout buffer, and its doorbell fails.
    peer.retire(1);
    pump();
    assert_eq!(*presented.lock().unwrap(), [0]);
    assert_eq!(*released.lock().unwrap(), [1], "the faulted frame kept its scanout buffer");
    assert!(matches!(waiting.poll(), Some(Err(_))));
    assert!(hal.frame_completion(sid).is_err());
    // Nothing reaches the display after the fault.
    frame(&mut w, 3);
    hal.submit(&w.buf());
    pump();
    assert_eq!((presented.lock().unwrap().len(), released.lock().unwrap().len(), peer.kicks()), (1, 1, 1));
    peer.retire(2);
    hal.before_exit();
    assert_eq!(peer.live_pages(),0);
}

#[test]
fn a_depth_attachment_binds_its_zls_plane_and_the_pipeline_raster_state() {
    use apple_agx::desc::{ZlsControlDesc, ZlsFormat, ZlsLoadOp, ZlsStoreOp, ZlsTiling};
    let shaders = shaders();
    let mut peer = mock::Peer::new();
    let hal = Hal::new();
    register_display(&hal, &peer, Display::new(), makepad_os_hal_agx::NoAgxInput);
    let sid = hal.open(&OpenReq {backend:BACKEND_ID,dpi_hint:1.,..Default::default()}).session;
    let mut w = CmdWriter::new(sid);
    let (rtt, depth, pipeline) = (Id::new(0,1), Id::new(5,1), Id::new(3,1));
    draw_objects(&mut w, &shaders);
    w.texture_create(depth,usage::RENDER_TARGET,format::DEPTH32F,64,32,[1,1],Default::default());
    // Less with depth writes, back faces culled, clockwise front faces.
    let state = RenderStateDesc { depth_compare: 1, state_flags: render_state_flags::DEPTH_TEST | render_state_flags::DEPTH_WRITE,
        cull: 2, front_face: 1, ..Default::default() };
    let (code, bin) = &shaders[2];
    let desc = PipelineDesc { instance_stride:bin.instance_words,outputs:1,..Default::default() };
    w.pipeline_create(pipeline,DIALECT,Default::default(),&CmdWriter::pipeline_blob_with_state(desc,code,&[],&[],&state));
    hal.submit(&w.buf());
    w.clear();
    w.frame_begin(1,Default::default());
    let uni = w.put_uniform(&[0x3f80_0000u32;64]);
    w.pass(Pass {color: [rtt,Id::NONE,Id::NONE,Id::NONE], depth, load:[pass_load::CLEAR;5], clear:[[0.25,0.5,1.,1.];4],
        clear_depth: 0.5, uniforms:uni, ..Default::default()});
    let tex = w.put_ids(&[Id::new(1,1)]);
    w.draw(Draw {pipeline,vb:Id::new(0,1),ib:Id::new(1,1),inst:Inst::buffer(Id::new(2,1),0,1),index:[0,6],
        flags:Draw::BLEND,scissor:[2.,3.,28.,20.],tex,uniforms:[uni;4],ubufs:[Id::NONE;4],..Default::default()});
    w.frame_end(rtt,target::TEXTURE);
    hal.submit(&w.buf());
    assert_eq!(peer.kicks(), 1);
    // The 3D command's ZLS register pairs: load and store of the Z32F plane, no stencil plane.
    let reg = |i: u64| peer.fragment_quad(1, 0x84 + i*12);
    let plane = reg(32);
    assert!(plane >= 0x20_0000_0000 && plane % 0x4000 == 0 && peer.mapped(plane), "{plane:#x}");
    assert_eq!([reg(33), reg(34), reg(35)], [plane, 0, 0]);
    // One 16 KiB page of GPU-tiled Z32F covers 64x32.
    assert_eq!([reg(40), reg(41), reg(42), reg(43)], [1, 1, 0, 0]);
    let control = ZlsControlDesc { format: ZlsFormat::Z32Float, load: ZlsLoadOp::Ignore, store: ZlsStoreOp::Store,
        z_tiling: ZlsTiling::Gpu, s_tiling: ZlsTiling::Gpu, z_compress: false, s_compress: false };
    assert_eq!(peer.fragment_quad(1, 0x938), control.encode_word());
    assert_eq!(peer.fragment_word(1, 0xa28), 0.5f32.to_bits());
    let ppp = peer.first_ppp(1);
    let word = |off: u64| u32::from_le_bytes(peer.bytes(ppp + 0x40 + off, 4).try_into().unwrap());
    assert_eq!([word(0x38), word(0x40), word(0x54)], [1 << 24, 1 << 24, 0x0720_0000]);
    assert_eq!(word(0x70), 2 | (1 << 7) | (1 << 10));
    peer.retire(1);
    hal.before_exit();
    assert_eq!(peer.live_pages(),0);
}

/// What `pick` finds among the events a pump delivers to the session, in order.
fn pumped<T>(hal: &Hal, sid: u32, mut pick: impl FnMut(HalEvent<'_>) -> Option<T>) -> Vec<T> {
    let mut events = EventStore::new(sid,128,8192);
    let mut buf = events.buf();
    let n = hal.pump(0,&mut buf);
    events.reader(n, buf.arena_len).filter_map(|(_, ev)| pick(ev)).collect()
}

#[test]
fn a_lost_gpu_restarts_and_the_apps_objects_draw_again() {
    let _display = DISPLAY_TEST.lock().unwrap_or_else(|p| p.into_inner());
    let shaders = shaders();
    let mut peer = mock::Peer::new();
    peer.0.lock().unwrap().restarts = true;
    let display = Display::new();
    display.available.store(true,std::sync::atomic::Ordering::Release);
    let (presented, released) = (display.presented.clone(), display.released.clone());
    let hal = Hal::new();
    register_display(&hal, &peer, display, makepad_os_hal_agx::NoAgxInput);
    let info = hal.open(&OpenReq {backend:BACKEND_ID,dpi_hint:1.,..Default::default()});
    assert_ne!(info.flags & info_flags::DEVICE_RESET, 0);
    let sid = info.session;
    let win = Id::new(0,1);
    let mut w = CmdWriter::new(sid);
    w.window_create(win,window_kind::NORMAL,Id::NONE,[0.,0.,1920.,1080.],false);
    draw_objects(&mut w, &shaders);
    let frame = |w: &mut CmdWriter, n: u64| {
        w.frame_begin(n,Default::default());
        let uni = w.put_uniform(&[0x3f80_0000u32;64]);
        w.pass(Pass {color: [Id::NONE;4], depth:Id::NONE, load:[pass_load::CLEAR;5],
            clear:[[0.25,0.5,1.,1.];4], uniforms:uni,..Default::default()});
        let tex = w.put_ids(&[Id::new(1,1)]);
        w.draw(Draw {pipeline:Id::new(2,1),vb:Id::new(0,1),ib:Id::new(1,1),inst:Inst::buffer(Id::new(2,1),0,1),index:[0,6],
            flags:Draw::BLEND,scissor:[2.,3.,28.,20.],tex,uniforms:[uni;4],ubufs:[Id::NONE;4],..Default::default()});
        w.frame_end(win,target::WINDOW);
    };
    frame(&mut w, 1);
    hal.submit(&w.buf());
    assert_eq!(peer.kicks(), 1);
    pumped(&hal, sid, |_| None::<()>);

    peer.time_out(None);
    let heard = pumped(&hal, sid, |ev| match ev {
        HalEvent::DeviceLost { .. } => Some("lost"),
        HalEvent::DeviceReset { .. } => Some("reset"),
        HalEvent::PipelineReady { .. } => Some("pipeline"),
        HalEvent::PipelineFailed { .. } => Some("failed"),
        _ => None,
    });
    assert_eq!(heard, ["lost", "pipeline", "pipeline", "pipeline", "reset"]);
    assert_eq!((peer.kicks(), &released.lock().unwrap()[..]), (0, &[0][..]), "the display has its buffer back");

    // The same ids draw on the new device, with only their contents sent again.
    w.clear();
    w.buffer_update(Id::new(1,1),0,&[0,0,1,0,2,0,2,0,1,0,3,0]);
    w.buffer_update(Id::new(2,1),0,&[0x40;1024]);
    w.buffer_update(Id::new(0,1),0,&[0x3f;32]);
    frame(&mut w, 2);
    hal.submit(&w.buf());
    assert_eq!(peer.kicks(), 1);
    peer.retire(1);
    let done = pumped(&hal, sid, |ev| match ev { HalEvent::FrameDone { frame, .. } => Some(frame), _ => None });
    assert_eq!((done, &presented.lock().unwrap()[..]), (vec![2], &[0][..]));
    hal.before_exit();
    assert_eq!(peer.live_pages(), 0);
}

#[test]
fn an_import_maps_the_owners_frames_and_holds_them_past_the_owners_destroy() {
    let _display = DISPLAY_TEST.lock().unwrap_or_else(|p| p.into_inner());
    let shaders = shaders();
    let mut peer = mock::Peer::new();
    let hal = Hal::new();
    register_display(&hal, &peer, Display::new(), makepad_os_hal_agx::NoAgxInput);
    let req = OpenReq {backend:BACKEND_ID,dpi_hint:1.,..Default::default()};
    // The owner's session is the desktop's: the reader's work goes through the apps queue.
    let (owner, reader) = (hal.open(&req).session, hal.open(&req).session);
    let (rtt, shared, depth, import) = (Id::new(0,1), Id::new(6,1), Id::new(7,1), Id::new(6,1));
    let shares = |sid| pumped(&hal, sid, |ev| match ev { HalEvent::TextureShared { texture, handle } => Some((texture, handle)), _ => None });
    let imports = |sid| pumped(&hal, sid, |ev| match ev { HalEvent::TextureImported { texture, ok } => Some((texture.index, ok)), _ => None });
    let pump = |sid| { pumped(&hal, sid, |_| None::<()>); };
    let frame = |w: &mut CmdWriter, n: u64, source: Id| {
        w.clear();
        w.frame_begin(n,Default::default());
        let uni = w.put_uniform(&[0x3f80_0000u32;64]);
        w.pass(Pass {color: [rtt,Id::NONE,Id::NONE,Id::NONE], depth:Id::NONE,
            load:[pass_load::CLEAR;5], clear:[[0.25,0.5,1.,1.];4], uniforms:uni,..Default::default()});
        let tex = w.put_ids(&[source]);
        w.draw(Draw {pipeline:Id::new(2,1),vb:Id::new(0,1),ib:Id::new(1,1),inst:Inst::buffer(Id::new(2,1),0,1),index:[0,6],
            flags:Draw::BLEND,scissor:[2.,3.,28.,20.],tex,uniforms:[uni;4],ubufs:[Id::NONE;4],..Default::default()});
        w.frame_end(rtt,target::TEXTURE);
    };
    let texels: Vec<u8> = (0..16u8).flat_map(|i| [i, 2*i, 3*i, 255]).collect();
    let mut a = CmdWriter::new(owner);
    draw_objects(&mut a, &shaders);
    a.texture_create(shared,usage::SAMPLED|usage::SHARED,format::RGBA8,8,2,[1,1],Default::default());
    a.texture_update_owned(shared,0,[0,0,8,2],0,texels.clone());
    a.texture_create(depth,usage::RENDER_TARGET,format::DEPTH32F,64,32,[1,1],Default::default());
    for id in [shared, shared, depth] { a.texture_share(id); }
    hal.submit(&a.buf());
    let handles = shares(owner);
    let handle = handles[0].1;
    assert_ne!(handle, 0);
    assert_eq!(handles, [(shared, handle), (shared, handle), (depth, 0)], "one handle per frames; GPU-tiled depth planes get none");

    // The owner samples its texture. The reader's write to its import waits for that pass.
    frame(&mut a, 1, shared);
    hal.submit(&a.buf());
    assert_eq!(peer.kicks(), 1);
    let owner_va = peer.first_texture(1);
    let mut b = CmdWriter::new(reader);
    draw_objects(&mut b, &shaders);
    b.texture_import(import, handle, texture_handle::NATIVE);
    b.texture_import(Id::new(7,1), handle, texture_handle::LUMA);
    b.texture_import(Id::new(8,1), handle + 1, texture_handle::NATIVE);
    b.texture_import(Id::new(9,1), 0, texture_handle::NATIVE);
    b.texture_update_owned(import,0,[0,0,1,1],0,vec![9;4]);
    hal.submit(&b.buf());
    assert_eq!(imports(reader), [(6, true), (7, false), (8, false), (9, false)], "only a NATIVE import of a handle handed out");
    assert_eq!(peer.bytes(owner_va, 4), &texels[..4], "a write to the import landed under a pass that samples the owner's frames");
    peer.retire(1);
    pump(owner);
    assert_eq!(peer.bytes(owner_va, 4), [9;4], "the import writes the owner's frames");

    // The reader samples its import: a second VA on the same frames.
    frame(&mut b, 1, import);
    hal.submit(&b.buf());
    assert_eq!(peer.kicks(), 2);
    let import_va = peer.first_texture(2);
    assert_ne!(import_va, owner_va);
    let mut written = texels.clone();
    written[..4].fill(9);
    assert_eq!(peer.bytes(import_va, written.len()), written);
    peer.retire(2);
    pump(reader);

    // The owner's destroy revokes the handle and unmaps its VA. The import keeps the frames.
    let held = peer.live_pages();
    a.clear();
    a.texture_destroy(shared);
    hal.submit(&a.buf());
    b.clear();
    b.texture_import(Id::new(10,1), handle, texture_handle::NATIVE);
    hal.submit(&b.buf());
    assert_eq!(imports(reader), [(10, false)], "a revoked handle");
    assert!(!peer.mapped(owner_va));
    assert_eq!(peer.live_pages(), held, "the owner's destroy freed frames an import holds");

    // Still sampled with the owner gone, and freed once the last pass that samples them retires.
    frame(&mut b, 2, import);
    b.texture_destroy(import);
    hal.submit(&b.buf());
    assert_eq!((peer.kicks(), peer.first_texture(3)), (3, import_va));
    let in_flight = peer.live_pages();
    assert_eq!(peer.bytes(import_va, 4), [9;4], "freed under the pass that samples them");
    peer.retire(3);
    pump(reader);
    assert!(!peer.mapped(import_va));
    assert_eq!(peer.live_pages(), in_flight - 1, "the last holder frees the frame, once");

    // Closing the owner's session revokes its handles too. The import made before keeps its frames.
    let other = Id::new(11,1);
    a.clear();
    a.texture_create(other,usage::SAMPLED,format::RGBA8,8,2,[1,1],Default::default());
    a.texture_share(other);
    hal.submit(&a.buf());
    let handles = shares(owner);
    let second = handles[0].1;
    assert_eq!(handles, [(other, second)]);
    assert!(second != 0 && second != handle, "a handle is never reused");
    b.clear();
    b.texture_import(Id::new(12,1), second, texture_handle::NATIVE);
    hal.submit(&b.buf());
    assert!(hal.close(owner));
    b.clear();
    b.texture_import(Id::new(13,1), second, texture_handle::NATIVE);
    hal.submit(&b.buf());
    assert_eq!(imports(reader), [(12, true), (13, false)]);
    hal.before_exit();
    assert_eq!(peer.live_pages(), 0);
}

#[test]
fn a_fault_ends_every_share_and_shutdown_frees_the_shared_frames_once() {
    let mut peer = mock::Peer::new();
    let hal = Hal::new();
    register_display(&hal, &peer, Display::new(), makepad_os_hal_agx::NoAgxInput);
    let req = OpenReq {backend:BACKEND_ID,dpi_hint:1.,..Default::default()};
    let (owner, reader) = (hal.open(&req).session, hal.open(&req).session);
    let (rtt, shared) = (Id::new(0,1), Id::new(6,1));
    let handles = |sid| pumped(&hal, sid, |ev| match ev { HalEvent::TextureShared { handle, .. } => Some(handle), _ => None });
    let mut a = CmdWriter::new(owner);
    a.texture_create(rtt,usage::SAMPLED|usage::RENDER_TARGET,format::RGBA8,64,32,[1,1],Default::default());
    a.texture_create(shared,usage::SAMPLED,format::RGBA8,8,2,[1,1],Default::default());
    a.texture_share(shared);
    hal.submit(&a.buf());
    let handle = handles(owner)[0];
    let mut b = CmdWriter::new(reader);
    b.texture_import(Id::new(6,1), handle, texture_handle::NATIVE);
    hal.submit(&b.buf());
    // The owner's next pass never gets its doorbell: the queue stops for good.
    peer.fail_kick(Some(1));
    a.clear();
    a.frame_begin(1,Default::default());
    a.pass(Pass {color: [rtt,Id::NONE,Id::NONE,Id::NONE], depth:Id::NONE, load:[pass_load::CLEAR;5], clear:[[0.25,0.5,1.,1.];4],
        ..Default::default()});
    a.frame_end(rtt,target::TEXTURE);
    hal.submit(&a.buf());
    assert_eq!(peer.kicks(), 0);
    a.clear();
    a.texture_share(shared);
    hal.submit(&a.buf());
    b.clear();
    b.texture_import(Id::new(7,1), handle, texture_handle::NATIVE);
    hal.submit(&b.buf());
    assert_eq!(handles(owner), [0], "no share after a fault");
    let imports = pumped(&hal, reader, |ev| match ev { HalEvent::TextureImported { texture, ok } => Some((texture.index, ok)), _ => None });
    assert_eq!(imports, [(6, true), (7, false)], "no import after a fault");
    // The import's VA and the owner's both map the frames: shutdown frees them once.
    peer.retire(1);
    hal.before_exit();
    assert_eq!(peer.live_pages(), 0);
}

#[test]
fn every_session_shares_the_clipboard_and_the_primary_selection() {
    use makepad_hal::clipboard::ClipboardData;
    let peer = mock::Peer::new();
    let hal = Hal::new();
    register_worker(&hal, &peer, Display::new());
    let req = OpenReq {backend:BACKEND_ID,dpi_hint:1.,..Default::default()};
    let (copier, paster) = (hal.open(&req).session, hal.open(&req).session);
    let submit = |sid: u32, write: &dyn Fn(&mut CmdWriter)| {
        let mut w = CmdWriter::new(sid);
        write(&mut w);
        hal.submit(&w.buf());
    };
    // The worker answers a read without any pump; the session hears it on its next one.
    let read = |sid: u32, req: u64, primary: bool| {
        submit(sid, &|w: &mut CmdWriter| w.clip_read(req, primary));
        let mut answers = Vec::new();
        until("the clipboard answer", || {
            answers.extend(pumped(&hal, sid, |ev| match ev {
                HalEvent::Clipboard { req, supported, content } => Some((req, supported, ClipboardData::read(content))),
                _ => None,
            }));
            !answers.is_empty()
        });
        assert_eq!(answers.len(), 1, "one answer a read");
        let (answered, supported, data) = answers.pop().unwrap();
        assert_eq!((answered, supported), (req, true));
        data.expect("a packed clipboard")
    };
    assert_eq!(read(paster, 1, false), ClipboardData::default(), "an empty clipboard still answers");
    let copy = ClipboardData {
        text: "naïve café ✓ 📋\r\nline two".into(),
        html: "<p>naïve <b>café</b></p>".into(),
        markdown: "naïve **café**".into(),
        png: vec![0x89, b'P', b'N', b'G', 0x0d, 0x0a, 0x1a, 0x0a, 0x00, 0xff],
        files: vec![("file:///notes/a%20b.txt".into(), "/notes/a b.txt".into())],
        rgba: Some((2, 1, vec![255, 0, 0, 255, 0, 0, 255, 128])),
        mimes: vec![("application/octet-stream".into(), (0..=255).collect())],
    };
    submit(copier, &|w: &mut CmdWriter| w.clip_set(&copy.pack()));
    assert_eq!(read(paster, 2, false), copy, "another session pastes every representation byte for byte");
    assert_eq!(read(paster, 3, true), ClipboardData::default(), "a copy leaves the primary selection alone");
    submit(copier, &|w: &mut CmdWriter| w.selection_set("sélection".as_bytes()));
    assert_eq!(read(paster, 4, true), ClipboardData { text: "sélection".into(), ..Default::default() });
    assert_eq!(read(copier, 5, false), copy, "a selection leaves the clipboard alone");
    let replaced = ClipboardData { text: "second".into(), ..Default::default() };
    submit(paster, &|w: &mut CmdWriter| w.clip_set(&replaced.pack()));
    assert_eq!(read(copier, 6, false), replaced, "the last copy wins, whichever session made it");
    hal.before_exit();
    assert_eq!(peer.live_pages(), 0);
}

/// What a session heard since the last pump: its finished frames, and whether the GPU was lost.
fn finished(hal: &Hal, sid: u32) -> Vec<u64> {
    pumped(hal, sid, |ev| match ev {
        HalEvent::FrameDone { frame, .. } => Some(frame),
        HalEvent::DeviceLost { .. } => panic!("the GPU was given up for lost"),
        _ => None,
    })
}

#[test]
fn a_pass_short_of_memory_waits_or_is_skipped_and_the_gpu_stays_up() {
    let mut peer = mock::Peer::new();
    let hal = Hal::new();
    register_display(&hal, &peer, Display::new(), makepad_os_hal_agx::NoAgxInput);
    let sid = hal.open(&OpenReq {backend:BACKEND_ID,dpi_hint:1.,..Default::default()}).session;
    let (small, large) = (Id::new(0,1), Id::new(1,1));
    let mut w = CmdWriter::new(sid);
    w.texture_create(small,usage::RENDER_TARGET,format::RGBA8,64,32,[1,1],Default::default());
    w.texture_create(large,usage::RENDER_TARGET,format::RGBA8,3840,2160,[1,1],Default::default());
    hal.submit(&w.buf());
    let mut draw = |frame: u64, target: Id| {
        w.clear();
        w.frame_begin(frame,Default::default());
        w.pass(Pass {color: [target,Id::NONE,Id::NONE,Id::NONE], depth:Id::NONE, load:[pass_load::CLEAR;5],
            clear:[[0.25,0.5,1.,1.];4], ..Default::default()});
        w.frame_end(target,target::TEXTURE);
        hal.submit(&w.buf());
    };
    draw(1, small);
    draw(2, small);
    peer.retire(1);
    peer.retire(2);
    assert_eq!(finished(&hal, sid), [1, 2]);
    draw(3, small);
    assert_eq!(peer.kicks(), 3);
    // Not one page free: the pass waits for the one in flight, and with nothing left to wait
    // for its frame ends undrawn.
    peer.0.lock().unwrap().page_limit = Some(0);
    draw(4, small);
    assert_eq!(peer.kicks(), 3);
    assert_eq!(finished(&hal, sid), [0u64; 0], "the frame waits for the one in flight");
    peer.retire(3);
    assert_eq!(finished(&hal, sid), [3, 4]);
    assert_eq!(peer.kicks(), 3, "no memory, no pass");
    // No page beyond those in use: the large target draws on what the idle slots kept.
    peer.0.lock().unwrap().page_limit = None;
    for (frame, kick) in [(5, 4), (6, 5)] {
        draw(frame, small);
        peer.retire(kick);
        assert_eq!(finished(&hal, sid), [frame]);
    }
    let live = peer.live_pages();
    peer.0.lock().unwrap().page_limit = Some(live);
    draw(7, large);
    assert_eq!(peer.kicks(), 6);
    peer.retire(6);
    assert_eq!(finished(&hal, sid), [7]);
    hal.before_exit();
    assert_eq!(peer.live_pages(), 0);
}

#[test]
fn a_target_resized_at_every_step_of_a_scale_drag_keeps_its_memory_bounded() {
    let mut peer = mock::Peer::new();
    let hal = Hal::new();
    register_display(&hal, &peer, Display::new(), makepad_os_hal_agx::NoAgxInput);
    let sid = hal.open(&OpenReq {backend:BACKEND_ID,dpi_hint:1.,..Default::default()}).session;
    let mut w = CmdWriter::new(sid);
    let (mut kicks, mut peak, mut early) = (0, 0, 0);
    // There and back between 1.00x and 3.00x, faster than the GPU: two frames stay in flight.
    for step in 0..400u32 {
        let percent = if step < 200 { 100 + step } else { 500 - step };
        let side = |points: u32| points * percent / 100;
        w.clear();
        w.texture_create(Id::new(0,step+1),usage::SAMPLED|usage::RENDER_TARGET,format::RGBA8,side(320),side(180),[1,1],Default::default());
        w.frame_begin(u64::from(step)+1,Default::default());
        w.pass(Pass {color: [Id::new(0,step+1),Id::NONE,Id::NONE,Id::NONE], depth:Id::NONE, load:[pass_load::CLEAR;5],
            clear:[[0.25,0.5,1.,1.];4], ..Default::default()});
        w.frame_end(Id::new(0,step+1),target::TEXTURE);
        hal.submit(&w.buf());
        if peer.kicks() - kicks > 2 {
            kicks += 1;
            peer.retire(kicks);
        }
        finished(&hal, sid);
        peak = peak.max(peer.live_pages());
        if step == 200 { early = peak; }
    }
    assert_eq!(peer.kicks(), 400, "every step drew");
    assert!(peak <= early + early / 8, "the way back needs no more than the way there: {peak} after {early} pages");
    while kicks < 400 { kicks += 1; peer.retire(kicks); }
    assert_eq!(finished(&hal, sid).last(), Some(&400));
    hal.before_exit();
    assert_eq!(peer.live_pages(), 0);
}
