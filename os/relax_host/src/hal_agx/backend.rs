// SPDX-License-Identifier: MIT OR Apache-2.0
//! The HAL-facing side of the renderer and its resident worker.
//!
//! [`Core`] owns the device, the scanout and every GPU resource behind its own mutex, which is
//! held only for CPU work: nothing under it waits for the GPU, the display or the encoder. With a
//! worker ([`AgxBackend::with_worker`]) the HAL's calls only record and enqueue, and the worker
//! submits, retires, presents, answers completions and recycles. It never takes the HAL's world:
//! it stamps what it finished, leaves it in the core and rings the sessions, and whichever pump
//! steps next publishes it. Without a worker the same turn runs on the caller.
//!
//! Lock order: the HAL's world, then the core.
#![forbid(unsafe_code)]

use super::*;
use std::sync::MutexGuard;
use std::thread::JoinHandle;

pub(super) struct Shared<M, R, T, S> {
    core: Mutex<Core<M, R, T, S>>,
    beat: Beat,
    /// The scanout size the windows were last told, width in the high half. Written under
    /// the world lock with the geometry events, so the pump's input follows them.
    display: AtomicU64,
    /// Set by a board whose GPU interrupt unparks the worker.
    completion_irq: AtomicBool,
    /// The worker finished something no step has published yet.
    news: AtomicBool,
}

/// A worker woken by the GPU interrupt still turns this often, in case a wake is lost.
const IRQ_SAFETY_NS: u64 = 50_000_000;

/// The wait before the GPU restarts again soon after a restart, doubled for each one.
const RESTART_RETRY_NS: u64 = 250_000_000;
/// A GPU that ran this long since its last restart restarts at once.
const RESTART_CALM_NS: u64 = 10_000_000_000;

/// A display VSync count that stands still this long while frames reach it is reported.
const VSYNC_STALL_NS: u64 = 3_000_000_000;

/// The display tick after `now`: on the VSync grid when the display reports one.
fn next_tick(vsync: Option<&VsyncClock>, now: u64) -> u64 {
    let period = display_period_ns().max(1);
    match vsync.and_then(|clock| clock()) {
        Some((_, latch)) if latch != 0 && latch <= now => latch + ((now - latch) / period + 1) * period,
        Some((_, latch)) if latch > now => latch,
        _ => now.saturating_add(period),
    }
}

/// The direct display's beat: the `FrameReady` ticks, on the display's VSync grid when it
/// reports one, and a watch on that VSync count. Written under the world lock.
pub(super) struct Beat {
    /// The next tick, 0 before the first. Set by the pump and by presented frames.
    tick: AtomicU64,
    /// The desktop asked for a beat it has not had: only then does a tick wake its pump.
    wanted: AtomicBool,
    /// The display's VSync clock, which the ticks lock to.
    vsync: Option<VsyncClock>,
    /// The VSync count last seen, and when it last moved (0: not yet seen).
    vsync_count: AtomicU64,
    vsync_moved_ns: AtomicU64,
    /// The count's stall was reported and it has not moved since.
    vsync_stalled: AtomicBool,
}

/// What [`Beat::watch_vsync`] has to report.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum VsyncNews {
    /// The count stood still this long while frames reached the display.
    Stalled { count: u64, for_ns: u64 },
    /// It moves again after a reported stall.
    Moving { count: u64, after_ns: u64 },
}

impl Beat {
    fn new(vsync: Option<VsyncClock>) -> Self {
        Self { tick: AtomicU64::new(0), wanted: AtomicBool::new(false), vsync, vsync_count: AtomicU64::new(0), vsync_moved_ns: AtomicU64::new(0),
            vsync_stalled: AtomicBool::new(false) }
    }

    /// The display tick after `now`.
    fn after(&self, now: u64) -> u64 {
        next_tick(self.vsync.as_ref(), now)
    }

    fn want(&self) { self.wanted.store(true, Ordering::Release); }

    /// When the pump owes the desktop a beat: the current tick, which may have passed. None
    /// while nobody asked, so a static desktop has no deadline.
    fn due(&self) -> Option<u64> {
        self.wanted.load(Ordering::Acquire).then(|| self.tick.load(Ordering::Acquire))
    }

    /// Takes the beat due at `now` and starts the next tick, which its `FrameReady` announces.
    fn take(&self, now: u64) -> Option<u64> {
        if self.due().is_none_or(|due| now < due) { return None; }
        self.wanted.store(false, Ordering::Release);
        let next = self.after(now);
        self.tick.store(next, Ordering::Release);
        Some(next)
    }

    /// A window's frame reached the display at `now`: the tick its `FrameReady` announces.
    /// A `paced` window, the one the pump beats, hears it only if it asked and once the current
    /// tick is due, so a GPU that retires frames early cannot drive it faster than the display.
    fn presented(&self, now: u64, paced: bool) -> Option<u64> {
        if paced { return self.take(now); }
        let next = self.after(now);
        self.tick.store(next, Ordering::Release);
        Some(next)
    }

    /// Weighs the display's VSync count as a frame reaches it at `now`: a count that stood
    /// still for [`VSYNC_STALL_NS`] is news once, and so is its moving again.
    fn watch_vsync(&self, now: u64) -> Option<VsyncNews> {
        let (count, _) = self.vsync.as_ref().and_then(|clock| clock())?;
        let moved = self.vsync_moved_ns.load(Ordering::Relaxed);
        if moved == 0 || count != self.vsync_count.load(Ordering::Relaxed) {
            self.vsync_count.store(count, Ordering::Relaxed);
            self.vsync_moved_ns.store(now.max(1), Ordering::Relaxed);
            let stalled = self.vsync_stalled.swap(false, Ordering::Relaxed);
            return stalled.then(|| VsyncNews::Moving { count, after_ns: now.saturating_sub(moved) });
        }
        let still = now.saturating_sub(moved);
        (still >= VSYNC_STALL_NS && !self.vsync_stalled.swap(true, Ordering::Relaxed))
            .then_some(VsyncNews::Stalled { count, for_ns: still })
    }
}

impl<M, R, T, S> Shared<M, R, T, S> {
    pub(super) fn core(&self) -> MutexGuard<'_, Core<M, R, T, S>> {
        self.core.lock().unwrap_or_else(|p| p.into_inner())
    }

    fn display(&self) -> (u32, u32) {
        let size = self.display.load(Ordering::Acquire);
        ((size >> 32) as u32, size as u32)
    }
}

fn pack_display((width, height): (u32, u32)) -> u64 {
    u64::from(width) << 32 | u64::from(height)
}

struct Worker {
    stop: Arc<AtomicBool>,
    thread: Option<JoinHandle<()>>,
}

impl Worker {
    /// Lock-free. A wake before the worker parks is kept.
    fn wake(&self) {
        if let Some(thread) = &self.thread { thread.thread().unpark(); }
    }
}

impl Drop for Worker {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Release);
        self.wake();
        let Some(thread) = self.thread.take() else { return };
        makepad_hal::may_wait();
        let _ = thread.join();
    }
}

/// The restarts of a lost GPU, which the pumps make: every session's objects are made again
/// under the world.
#[derive(Default)]
struct Recovery {
    /// When to try, while the GPU is lost.
    due: Option<u64>,
    /// Restarts tried with no calm since.
    tries: u32,
    last_ns: u64,
}

impl Recovery {
    fn lost(&mut self, now: u64) {
        if now.saturating_sub(self.last_ns) > RESTART_CALM_NS { self.tries = 0; }
        self.due = Some(now + if self.tries == 0 { 0 } else { RESTART_RETRY_NS << (self.tries - 1).min(6) });
    }

    /// Counts a try that ended at `now`. A failed one is due again later.
    fn tried(&mut self, now: u64, restarted: bool) {
        self.last_ns = now;
        self.tries += 1;
        self.due = None;
        if !restarted { self.lost(now); }
    }
}

pub struct AgxBackend<M, R, T, S> {
    shared: Arc<Shared<M, R, T, S>>,
    worker: Option<Worker>,
    worker_setup: Option<Box<dyn FnOnce() + Send>>,
    input: Box<dyn AgxInputPoller>,
    pointer: PointerState,
    active_session: Option<u32>,
    /// The active session's direct-display window: the pump's copy, so input needs no core lock.
    input_window: Option<Id>,
    ahead: PipelinesAhead<Result<Program, String>>,
    /// The board can boot the GPU again.
    restarts: bool,
    recovery: Recovery,
    /// The last time the pump polled the input, for [`AgxInputPoller::poll_every_ns`].
    polled_ns: u64,
}

fn display_scale((width, height): (u32, u32)) -> f64 {
    if width >= 3200 || height >= 1800 { 2.0 } else { 1.0 }
}

impl<M: AgxMmio, R: UatMemory, T: GfxRtkitTransport, S: AgxScanoutTarget> AgxBackend<M, R, T, S> {
    pub fn new(device: AgxDevice<M, R, T>, scanout: S) -> Result<Self, String> {
        let core = Core::new(device, scanout)?;
        let ahead = core.ahead.clone();
        let restarts = core.device.can_restart();
        let display = (core.display.width(), core.display.height());
        let pointer = PointerState {
            x: f64::from(display.0) * 0.5,
            y: f64::from(display.1) * 0.5,
            ..Default::default()
        };
        let beat = Beat::new(Some(virtual_screen::vsync_clock(core.screen_epoch.clone(), core.scanout.vsync_clock())));
        let shared = Arc::new(Shared { core: Mutex::new(core), beat,
            display: AtomicU64::new(pack_display(display)), completion_irq: AtomicBool::new(false),
            news: AtomicBool::new(false) });
        Ok(Self { shared, worker: None, worker_setup: None, input: Box::new(NoAgxInput), pointer, active_session: None,
            input_window: None, ahead, restarts, recovery: Recovery::default(), polled_ns: 0 })
    }

    pub fn with_input(mut self, input: impl AgxInputPoller + 'static) -> Self {
        self.input = Box::new(input);
        self
    }

    /// The board's GPU interrupt unparks the thread that services the device, so the worker
    /// parks until then instead of polling for retirement.
    pub fn with_completion_irq(self, irq: bool) -> Self {
        self.shared.completion_irq.store(irq, Ordering::Release);
        self
    }

    /// One budget per VM, shared by every Venus context opened by its decoder.
    /// The opener does not keep a stopped backend alive.
    pub fn guest_factory(&self, cap: u64) -> impl Fn() -> Result<device::gpu_exec::AgxGpuContext<M,R,T,S>,
        makepad_os_agx_isa::gpu_exec::GpuError> + Send + Sync + 'static
    where M: Send + 'static, R: Send + 'static, T: Send + 'static, S: 'static
    {
        let shared = Arc::downgrade(&self.shared);
        let used = Arc::new(AtomicU64::new(0));
        move || device::gpu_exec::AgxGpuContext::open(shared.upgrade(), cap, used.clone())
    }

    /// Runs `setup` first thing on the worker's thread. Call before [`Self::with_worker`].
    pub fn with_worker_setup(mut self, setup: impl FnOnce() + Send + 'static) -> Self {
        self.worker_setup = Some(Box::new(setup));
        self
    }

    /// Starts the resident GPU worker. From here the queue advances whether or not any
    /// application pumps. `sessions` rings the ones with something finished to publish, `all`
    /// every session when the display or the device itself changed.
    pub fn with_worker(mut self, sessions: SessionBells, all: Doorbell) -> Result<Self, String>
    where M: Send + 'static, R: Send + 'static, T: Send + 'static, S: 'static
    {
        let stop = Arc::new(AtomicBool::new(false));
        let (shared, stopped) = (self.shared.clone(), stop.clone());
        let setup = self.worker_setup.take();
        let thread = std::thread::Builder::new().name("agx-gpu".into())
            .spawn(move || {
                if let Some(setup) = setup { setup(); }
                run(&shared, &stopped, &sessions, &all)
            })
            .map_err(|e| format!("AGX worker: {e}"))?;
        self.worker = Some(Worker { stop, thread: Some(thread) });
        Ok(self)
    }

    fn kick(&self) {
        if let Some(worker) = &self.worker { worker.wake(); }
    }

    fn with_core<O>(&mut self, f: impl FnOnce(&mut Core<M, R, T, S>) -> O) -> O {
        let result = {
            let mut core = self.shared.core();
            let result = f(&mut core);
            if std::mem::take(&mut core.frame_requested) { self.shared.beat.want(); }
            result
        };
        self.kick();
        result
    }

    /// The turn a worker would make, on the caller, for a backend without one.
    fn turn_here(&mut self, world: &mut World) {
        if self.worker.is_some() { return; }
        // Like the worker, turn again at once while the queue asks for it.
        loop {
            let (more, out) = self.shared.core().turn();
            self.publish_finished(world);
            out.deliver();
            if !more { break; }
        }
    }

    /// What the queue finished goes to the world, in the order it finished.
    fn publish_finished(&mut self, world: &mut World) {
        let (done, geom) = {
            let mut core = self.shared.core();
            (core.take_done(), core.take_os_geom())
        };
        if self.restarts && done.iter().any(|d| matches!(d, Done::DeviceLost)) { self.recovery.lost(world.now()); }
        publish(done, world, &self.shared.beat, self.input_window.and(self.active_session));
        flush_os_geom(geom, world, &self.shared.display);
    }

    /// Restarts a lost GPU once that is due. The sessions have heard `DeviceLost`.
    fn recover(&mut self, world: &mut World) {
        if self.recovery.due.is_none_or(|due| world.now() < due) { return; }
        let start = clock_ns();
        let restarted = exec::device_reset(self, world);
        self.recovery.tried(world.now(), restarted);
        if restarted {
            eprintln!("[agx] GPU restarted in {} ms", clock_ns().saturating_sub(start) / 1_000_000);
            self.kick();
        }
    }

    fn drain_input(&mut self, world: &mut World, sid: u32) {
        const EV_SYN: u16 = 0;
        const EV_KEY: u16 = 1;
        const EV_REL: u16 = 2;
        const EV_ABS: u16 = 3;
        const REL_X: u16 = 0;
        const REL_Y: u16 = 1;
        const ABS_X: u16 = 0;
        const ABS_Y: u16 = 1;
        use makepad_os_wm::input::{BTN_LEFT, BTN_EXTRA};
        const SYN_REPORT: u16 = 0;

        let Some(win) = self.input_window else { return };
        let mut evs = [AgxInputEvent::default(); 64];
        let mut count = self.input.poll_events(&mut evs);
        if count < evs.len() {
            let mut q = injected_input();
            while count < evs.len() {
                let Some(ev) = q.pop_front() else { break };
                evs[count] = ev;
                count += 1;
            }
        }
        if count == 0 {
            return;
        }
        note_ui_activity();
        let now = world.now();
        let Some(s) = world.session_mut(sid) else { return };
        let display = self.shared.display();
        let scale = display_scale(display);
        let max_x = f64::from(display.0.saturating_sub(1));
        let max_y = f64::from(display.1.saturating_sub(1));
        // A mode change can shrink the screen under the pointer.
        self.pointer.x = self.pointer.x.min(max_x);
        self.pointer.y = self.pointer.y.min(max_y);
        s.events.set_time(now);

        for ev in &evs[..count] {
            // A tap can carry motion and a button in the same HID report.
            // Deliver the final position first so the click hits the hovered item.
            if self.pointer.dirty && ((ev.event_type == EV_SYN && ev.code == SYN_REPORT)
                || (ev.event_type == EV_KEY && (BTN_LEFT..=BTN_EXTRA).contains(&ev.code))) {
                s.events.mouse_move(win, self.pointer.x / scale, self.pointer.y / scale, 0.0, 0.0, self.pointer.mods);
                self.pointer.dirty = false;
            }
            match ev.event_type {
                EV_REL => match ev.code {
                    REL_X => {
                        self.pointer.x = (self.pointer.x + f64::from(ev.value) * scale).clamp(0.0, max_x);
                        self.pointer.dirty = true;
                    }
                    REL_Y => {
                        self.pointer.y = (self.pointer.y + f64::from(ev.value) * scale).clamp(0.0, max_y);
                        self.pointer.dirty = true;
                    }
                    _ => self.pointer.wheel.push(ev.code, ev.value),
                },
                EV_ABS => match ev.code {
                    ABS_X => {
                        self.pointer.x = f64::from(ev.value.max(0)).clamp(0.0, max_x);
                        self.pointer.dirty = true;
                    }
                    ABS_Y => {
                        self.pointer.y = f64::from(ev.value.max(0)).clamp(0.0, max_y);
                        self.pointer.dirty = true;
                    }
                    _ => {}
                },
                EV_KEY => {
                    if (BTN_LEFT..=BTN_EXTRA).contains(&ev.code) {
                        let b = 1u32 << (ev.code - BTN_LEFT);
                        if ev.value != 0 {
                            s.events.mouse_down(win, self.pointer.x / scale, self.pointer.y / scale, b, self.pointer.mods);
                        } else {
                            s.events.mouse_up(win, self.pointer.x / scale, self.pointer.y / scale, b, self.pointer.mods);
                        }
                    } else {
                        let down = ev.value != 0;
                        let repeat = ev.value == 2;
                        update_key_mods(&mut self.pointer.mods, ev.code, down);
                        let key = evdev_to_keycode(ev.code);
                        if key != keycode::UNKNOWN {
                            if down {
                                s.events.key_down(win, key, repeat, self.pointer.mods);
                                if let Some(ch) = keycode_to_ascii(key, self.pointer.mods) {
                                    let mut utf8 = [0u8; 4];
                                    let text = ch.encode_utf8(&mut utf8);
                                    s.events.text(win, 0, text.as_bytes(), 0);
                                }
                            } else {
                                s.events.key_up(win, key, self.pointer.mods);
                            }
                        }
                    }
                }
                EV_SYN if ev.code == SYN_REPORT => {
                    let precise = self.pointer.wheel.high_resolution();
                    if let Some((x, y)) = self.pointer.wheel.take() {
                        let unit = 32.0 / f64::from(makepad_os_wm::input::SCROLL_UNITS_PER_NOTCH);
                        s.events.scroll(win, self.pointer.x / scale, self.pointer.y / scale,
                            f64::from(x) * unit, f64::from(y) * unit, self.pointer.mods, precise, 0);
                    }
                }
                _ => {}
            }
        }
    }
}

/// What a turn owes to threads that hold no lock.
#[derive(Default)]
struct Outside {
    replies: Vec<(CompletionReply, Answer)>,
    first_frame: Option<FirstFrame>,
}

impl Outside {
    fn deliver(self) {
        for (reply, answer) in self.replies { reply.send(answer); }
        if let Some(frame) = self.first_frame { frame.deliver(); }
    }
}

/// The sessions a worker's turn has news for.
struct Rings {
    /// `(session, a window frame of it)`.
    sessions: Vec<(u32, bool)>,
    all: bool,
}

/// Window geometry the world is owed, with the display it describes.
pub(crate) struct OsGeom {
    /// `(session, window, initial)`.
    pub windows: Vec<(u32, Id, bool)>,
    /// The scanout size in pixels.
    pub display: (u32, u32),
    /// The displays' generation and packed inventory, once there is a monitor or a virtual display.
    pub inventory: Option<(u64, Vec<u8>)>,
    /// The monitor changed: every window gets the inventory, not only new ones.
    pub changed: bool,
}

impl<M: AgxMmio, R: UatMemory, T: GfxRtkitTransport, S: AgxScanoutTarget> Core<M, R, T, S> {
    /// One non-waiting step of the queue. The flag asks for another turn at once.
    fn turn(&mut self) -> (bool, Outside) {
        let more = self.service();
        let out = Outside { replies: std::mem::take(&mut self.replies), first_frame: self.first_frame.take() };
        (more, out)
    }

    /// True when a turn left geometry for the world that no submit will flush.
    fn owes_geom(&self) -> bool {
        self.monitor_changed
    }

    /// A worker's turn, and who has to hear of it.
    fn worker_turn(&mut self) -> (bool, Outside, Rings) {
        let owed = self.owes_geom();
        let (more, out) = self.turn();
        let mut rings = Rings { sessions: Vec::new(), all: !owed && self.owes_geom() };
        for done in &self.done {
            match *done {
                Done::Frame { sid, presented, .. } => rings.sessions.push((sid, presented.is_some())),
                Done::Display { sid, .. } | Done::Readback { sid, .. } | Done::Clipboard { sid, .. } =>
                    rings.sessions.push((sid, false)),
                Done::DeviceLost => rings.all = true,
            }
        }
        self.told.append(&mut self.done);
        (more, out, rings)
    }

    /// Everything finished and not yet published, oldest first.
    fn take_done(&mut self) -> Vec<Done> {
        let mut done = std::mem::take(&mut self.told);
        done.append(&mut self.done);
        done
    }

    pub(crate) fn take_os_geom(&mut self) -> Option<OsGeom> {
        let changed = std::mem::take(&mut self.monitor_changed);
        if changed {
            for &(sid, id) in &self.direct_windows {
                if !self.pending_os_geom.iter().any(|&(s, w, _)| (s, w) == (sid, id)) {
                    self.pending_os_geom.push((sid, id, false));
                }
            }
        }
        if self.pending_os_geom.is_empty() {
            return None;
        }
        let display = (self.display.width(), self.display.height());
        let virtual_display = self.screen.as_ref().map(|s| s.asked);
        let generation = self.monitor.as_ref().map_or(0, |m| m.generation) + self.screen_changes;
        let inventory = (self.monitor.is_some() || self.screen_changes != 0)
            .then(|| (generation, display_snapshot(self.monitor.as_ref(), virtual_display, display).pack(display_scale(display))));
        Some(OsGeom { windows: std::mem::take(&mut self.pending_os_geom), display, inventory, changed })
    }
}

/// Tells each listed window its geometry and display.
fn flush_os_geom(geom: Option<OsGeom>, world: &mut World, shown: &AtomicU64) {
    let Some(OsGeom { windows, display, inventory, changed }) = geom else { return };
    shown.store(pack_display(display), Ordering::Release);
    let scale = display_scale(display);
    let (w, h) = (f64::from(display.0) / scale, f64::from(display.1) / scale);
    let rect = [0.0f32, 0.0, w as f32, h as f32];
    let refresh_hz = (1_000_000_000.0 / display_period_ns().max(1) as f64) as f32;
    for (sid, id, initial) in windows {
        world.window_geom(sid, id, rect, scale as f32, window_state::FULLSCREEN);
        if let Some(s) = world.session_mut(sid) {
            if let Some((generation, inventory)) = inventory.as_ref().filter(|_| initial || changed) {
                s.events.direct_displays(id, *generation, inventory);
            }
            s.events.chrome(id, 0.0, 0.0, 0.0, 0.0, false);
            s.events.geom(id, 0.0, 0.0, w, h, scale as f32, window_state::FULLSCREEN);
            s.events.display(id, scale as f32, refresh_hz);
            if initial {
                s.events.focus(id, true);
                s.events.frame_ready(id, 0);
            }
        }
    }
}

/// Applies finished work to the world. `paced` is the session the pump beats on the display ticks.
fn publish(done: Vec<Done>, world: &mut World, beat: &Beat, paced: Option<u32>) {
    for item in done {
        match item {
            Done::Frame { sid, target, kind, frame, gpu_ns, presented, at } => {
                let now = world.now();
                let at = world.clock.manual.unwrap_or(at);
                if let Some(window_gpu_ns) = presented {
                    world.window_presented(sid, target, frame, window_gpu_ns, at);
                    match beat.watch_vsync(now) {
                        Some(VsyncNews::Stalled { count, for_ns }) => eprintln!(
                            "[agx] display VSync count {count} stood still for {} ms while frames reached it: the display shows none of them",
                            for_ns / 1_000_000),
                        Some(VsyncNews::Moving { count, after_ns }) => eprintln!(
                            "[agx] display VSync moves again at {count} after {} ms", after_ns / 1_000_000),
                        None => {}
                    }
                    if let Some(next) = beat.presented(now, paced == Some(sid)) {
                        emit_frame_ready(world, sid, now, next);
                    }
                }
                world.frame_done(sid, target, kind, frame, gpu_ns, at, [0.;2]);
            }
            Done::Display { sid, req, tag, refused } => {
                if let Some(s) = world.session_mut(sid) {
                    s.events.direct_display_result(req, tag, refused.is_none(), refused.unwrap_or_default().as_bytes());
                }
            }
            Done::Readback { sid, req, status, rect, pixels } => {
                if let Some(s) = world.session_mut(sid) {
                    s.events.readback(req, status, rect, pixels.map(|p| makepad_hal::lease::Lease::from_vec(p, 0)));
                }
            }
            Done::Clipboard { sid, req, content } => {
                if let Some(s) = world.session_mut(sid) {
                    s.events.clipboard(req, true, &content);
                }
            }
            Done::DeviceLost => { exec::device_lost(world); }
        }
    }
}

fn run<M: AgxMmio, R: UatMemory, T: GfxRtkitTransport, S: AgxScanoutTarget>(
    shared: &Shared<M, R, T, S>, stop: &AtomicBool, sessions: &SessionBells, all: &Doorbell,
) {
    while !stop.load(Ordering::Acquire) {
        let (more, out, rings, resting, soon) = {
            let mut core = shared.core();
            let (more, out, rings) = core.worker_turn();
            if rings.all || !rings.sessions.is_empty() { shared.news.store(true, Ordering::Release); }
            (more, out, rings, core.at_rest(), core.device.needs_poll())
        };
        out.deliver();
        for (sid, window) in rings.sessions { sessions.ring(sid, window); }
        if rings.all { all.ring(); }
        if more {
            std::thread::yield_now();
        } else {
            match worker_wait(resting, soon, shared.completion_irq.load(Ordering::Acquire), &shared.beat, clock_ns()) {
                Some(ns) => std::thread::park_timeout(std::time::Duration::from_nanos(ns)),
                None => std::thread::park(),
            }
        }
    }
}

/// How long the worker parks after a turn that left nothing to do at once. The GPU interrupt, a
/// submission or a buffer the display let go wakes it, so at rest it needs no time limit (`None`).
/// Without an interrupt it polls: fast while work is outstanding, at the display's pace for what
/// the firmware says on its own. What no interrupt may announce is looked at again `soon`, and a
/// frame waiting for a scanout buffer looks again at the next VSync at the latest.
fn worker_wait(resting: bool, soon: bool, irq: bool, beat: &Beat, now: u64) -> Option<u64> {
    if soon { return Some(BUSY_POLL_NS); }
    match (resting, irq) {
        (true, true) => None,
        (true, false) => Some(display_period_ns()),
        (false, true) => Some(beat.after(now).saturating_sub(now).clamp(BUSY_POLL_NS, IRQ_SAFETY_NS)),
        (false, false) => Some(BUSY_POLL_NS),
    }
}

/// The font service's uploads, which arrive outside a command batch.
impl<M: AgxMmio, R: UatMemory, T: GfxRtkitTransport, S: AgxScanoutTarget> Gpu for AgxBackend<M, R, T, S> {
    fn texture_create(&mut self, s: &mut Session, id: Id, t: &mut TextureObj) -> Result<(), String> {
        self.with_core(|c| c.texture_create(s, id, t))
    }
    fn texture_update(&mut self, s: &mut Session, id: Id, t: &TextureObj, mip: u16, rect: [u32;4], layer: u32, data: &[u8]) {
        self.with_core(|c| c.texture_update(s, id, t, mip, rect, layer, data))
    }
    fn texture_copy(&mut self, s: &mut Session, src: Id, dst: Id, p: &TextureCopyParams) { self.with_core(|c| c.texture_copy(s, src, dst, p)) }
    fn texture_destroy(&mut self, sid: u32, id: Id) { self.with_core(|c| c.texture_destroy(sid, id)) }
    fn texture_readback(&mut self, s: &mut Session, id: Id, req: u32, rect: [u32;4]) {
        self.with_core(|c| c.texture_readback(s, id, req, rect))
    }
    fn texture_share(&mut self, s: &mut Session, id: Id) { self.with_core(|c| c.texture_share(s, id)) }
    fn texture_import(&mut self, s: &mut Session, id: Id, handle: u64, flags: u32) -> Option<TextureObj> {
        self.with_core(|c| c.texture_import(s, id, handle, flags))
    }
    fn buffer_create(&mut self, s: &mut Session, id: Id, b: &mut BufferObj) -> Result<(), String> {
        self.with_core(|c| c.buffer_create(s, id, b))
    }
    fn buffer_update_parts(&mut self, s: &mut Session, id: Id, b: &mut BufferObj, parts: BufferParts<'_>) {
        self.with_core(|c| c.buffer_update_parts(s, id, b, parts))
    }
    fn buffer_destroy(&mut self, sid: u32, id: Id) { self.with_core(|c| c.buffer_destroy(sid, id)) }
    fn buffer_evictable(&mut self, sid: u32, id: Id) { self.with_core(|c| c.buffer_evictable(sid, id)) }
    fn pipeline_create(&mut self, s: &mut Session, id: Id, dialect: u32, blob: &PipelineBlob, attr: Attr) -> PipeStatus {
        self.with_core(|c| c.pipeline_create(s, id, dialect, blob, attr))
    }
    fn pipeline_destroy(&mut self, sid: u32, id: Id) -> bool { self.with_core(|c| c.pipeline_destroy(sid, id)) }
    fn frame(&mut self, s: &mut Session, sid: u32, target: Id, kind: u32, packet: u32, view: &CmdView, now: u64) -> Option<SubmittedFrame> {
        let answered = view.frames.get(packet as usize)
            .and_then(|p| s.stats.note_input_frame(p.meta.input_ns, p.meta.build_start_ns));
        self.with_core(|c| {
            if let Some(ns) = answered.filter(|_| c.active_session == Some(sid)) { c.costs.input(ns); }
            c.frame(s, sid, target, kind, packet, view, now)
        })
    }
    fn snapshot(&mut self, s: &mut Session, id: Id, req: u32) { self.with_core(|c| c.snapshot(s, id, req)) }
    fn window_closed(&mut self, sid: u32, id: Id) { self.with_core(|c| c.window_closed(sid, id)) }
    fn os(&mut self, sid: u32, cmd: exec::OsCmd) -> bool { self.with_core(|c| c.os(sid, cmd)) }
}

impl<M: AgxMmio, R: UatMemory, T: GfxRtkitTransport, S: AgxScanoutTarget> exec::DeviceReset for AgxBackend<M, R, T, S> {
    /// Waits for the coprocessor to sleep and boot, a few hundred milliseconds with the core
    /// locked: until then no session has anything to draw with.
    fn replace_device(&mut self, world: &mut World) -> Result<(), String> {
        self.shared.core().restart()?;
        self.publish_finished(world);
        Ok(())
    }

    fn rebuild_pipelines(&mut self, world: &mut World) {
        for sid in world.session_ids() {
            let Some(s) = world.session_mut(sid) else { continue };
            for id in s.pipelines.keys_of(sid) {
                let Ok(entry) = s.pipelines.get(sid, id) else { continue };
                let (dialect, bytes) = (entry.val.dialect, entry.val.blob.clone());
                let Some(blob) = PipelineBlob::parse(&bytes) else { continue };
                match self.pipeline_create(s, id, dialect, &blob, Attr::default()) {
                    PipeStatus::Failed(e) => s.events.pipeline_failed(id, e.as_bytes()),
                    _ => s.events.pipeline_ready(id),
                }
            }
        }
    }
}

impl<M: AgxMmio + Send, R: UatMemory + Send, T: GfxRtkitTransport + Send, S: AgxScanoutTarget> Backend for AgxBackend<M, R, T, S> {
    fn frame_completion(&mut self, session: u32, reply: CompletionReply) {
        {
            let mut core = self.shared.core();
            if let Some(error) = &core.fault { return reply.send(Err(error.clone())); }
            // The session's frames wait in its queue, then for their passes to retire.
            // An unrelated application cannot delay scanout capture.
            let desktop = core.active_session == Some(session);
            let queue = if desktop { &core.commands.desktop } else { &core.commands.apps };
            let retiring = core.finishing.iter().any(|f| matches!(f, Finishing::Frame { sid, .. } if *sid == session));
            if queue.is_empty() && !retiring { return reply.send(Ok(None)); }
            core.commands.push(desktop, Command::Completion(reply));
        }
        self.kick();
    }
    fn embedded_surfaces(&self) -> makepad_hal::session::SurfaceSpec {
        // A ring: each child frame draws a target the parent is not sampling.
        makepad_hal::session::SurfaceSpec { slots: makepad_hal::session::EMBEDDED_SLOTS_MAX as u32, format: format::RGBA8 }
    }
    fn info(&self) -> HalInfo {
        let mut info = HalInfo { backend: BACKEND_ID, dialect: DIALECT,
            flags: info_flags::DIRECT_DISPLAY | info_flags::DISPLAY_CLOCK | info_flags::PREFER_SDF_TEXT,
            formats: (1<<format::RGBA8) | (1<<format::BGRA8) | (1<<format::R8) | (1<<format::RG8)
                | (1<<format::RGBA32F) | (1<<format::RGBA16F) | (1<<format::R32F) | (1<<format::R32UINT)
                | (1<<format::DEPTH32F),
            msaa: 1, dpi: 1.,
            max_texture: apple_agx::desc::MAX_RT_DIM, max_window: self.shared.display().into(),
            device_kind: device_kind::INTEGRATED, vendor_id: 0x106b, uniform_align: UNIFORM_ALIGN, ..Default::default() };
        if self.restarts { info.flags |= info_flags::DEVICE_RESET; }
        info.set_device_name("Apple AGX G16G");
        info
    }
    fn work_ahead(&mut self, world: &World, sid: u32, view: &CmdView) -> Option<Box<dyn FnOnce() + Send>> {
        world.session(sid).filter(|s| s.attached && !s.closing)?;
        self.ahead.plan(sid, view, Program::decode, drop)
    }
    fn submit(&mut self, world: &mut World, sid: u32, view: &CmdView) {
        // One lock for the batch: the worker sees its passes together.
        let (geom, window) = {
            let mut core = self.shared.core();
            exec::submit(&mut *core, world, sid, view);
            self.ahead.end(sid);
            if std::mem::take(&mut core.frame_requested) { self.shared.beat.want(); }
            (core.take_os_geom(), core.direct_window(self.active_session))
        };
        self.input_window = window;
        flush_os_geom(geom, world, &self.shared.display);
        self.kick();
        self.turn_here(world);
    }
    fn deliver(&mut self, world: &mut World) {
        if self.shared.news.swap(false, Ordering::AcqRel) { self.publish_finished(world); }
    }
    fn step(&mut self, world: &mut World, sid: u32) {
        exec::step_timers(world,sid);
        if self.active_session == Some(sid) {
            self.polled_ns = world.now();
            self.drain_input(world, sid);
        }
        self.turn_here(world);
        self.deliver(world);
        self.recover(world);
        let now = world.now();
        if self.active_session != Some(sid) { return; }
        // The event loop limits in-flight frames. Its input, animations and
        // timers must keep getting the beats they ask for even while a GPU pass is outstanding.
        if let Some(next) = self.shared.beat.take(now) { emit_frame_ready(world, sid, now, next); }
    }
    fn next_due(&self, world: &World, sid: u32) -> Option<u64> {
        let timer_due = exec::next_timer(world, sid);
        let direct = self.active_session == Some(sid) && self.input_window.is_some();
        let input_due = (direct && !injected_input().events.is_empty()).then(|| world.now());
        // With a worker the pump sleeps until there is news for it.
        let busy_due = (self.worker.is_none() && self.shared.core().busy())
            .then(|| world.now().saturating_add(BUSY_POLL_NS));
        let display_due = self.shared.beat.due().filter(|_| direct);
        let poll_due = self.input.poll_every_ns().filter(|_| direct).map(|ns| self.polled_ns.saturating_add(ns));
        [timer_due, input_due, busy_due, display_due, poll_due, self.recovery.due].into_iter().flatten().min()
    }
    fn simulate_device_loss(&mut self) {
        if !self.restarts { return; }
        self.with_core(|c| c.lose("a simulated loss".into()));
        self.shared.news.store(true, Ordering::Release);
    }
    fn host_gpu(&mut self) -> Option<&mut dyn Gpu> { Some(self) }
    fn session_opened(&mut self, world: &mut World, sid: u32) {
        if sid != makepad_hal::session::HOST && self.active_session.is_none()
            && world.session(sid).is_some_and(|s| s.parent == 0 && !s.auxiliary) {
            self.active_session = Some(sid);
            self.input_window = self.with_core(|c| { c.active_session = Some(sid); c.direct_window(Some(sid)) });
            self.input.set_session(Some(sid));
        }
    }
    fn session_closed(&mut self, _: &mut World, sid: u32) {
        if self.active_session == Some(sid) {
            self.active_session = None;
            self.input_window = None;
            self.input.set_session(None);
        }
        self.with_core(|c| c.session_closed(sid));
    }
    fn before_exit(&mut self) {
        // Joined first: nothing else touches the device from here.
        self.worker = None;
        let mut core = self.shared.core();
        core.before_exit();
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use crate::mock::{Peer, TT};
    use apple_agx::fw::{BootConfig, PerfLevel, ThermalPolicy};
    use makepad_hal::direct::{DisplayCommand, DisplayInventory};

    const UHD60: AgxMode = (3840, 2160, 60_000);
    const HD120: AgxMode = (1920, 1080, 119_880);
    const HD60: AgxMode = (1920, 1080, 60_000);
    /// Scanout VAs below the data heap, where later swapchains go.
    const LATER_VA: u64 = 0x11_0000_0000;

    // The display clock is process-wide: one core at a time may retime it.
    pub(crate) static CLOCK: Mutex<()> = Mutex::new(());

    pub(crate) struct Display {
        pub buffers: Vec<AgxFramebuffer>,
        monitor: AgxDisplay,
        /// The buffers it hands out, in order, and what came back.
        pub free: VecDeque<usize>,
        pub presented: Vec<usize>,
        pub released: Vec<usize>,
        /// What `set_mode` answers, in order.
        pub script: VecDeque<Result<AgxModeChange, String>>,
        asked: Vec<AgxMode>,
        /// The buffers the next applied mode brings.
        pub resized: Option<Vec<AgxFramebuffer>>,
        /// How often the GPU was reported lost for good.
        pub lost: usize,
    }

    impl AgxScanoutTarget for Display {
        fn gpu_lost(&mut self) { self.lost += 1; }
        fn buffers(&self) -> &[AgxFramebuffer] { &self.buffers }
        fn acquire(&mut self) -> Result<Option<usize>, String> { Ok(self.free.pop_front()) }
        fn present(&mut self, i: usize) -> Result<(), String> { self.presented.push(i); Ok(()) }
        fn release(&mut self, i: usize) { self.released.push(i); }
        fn display(&self) -> Option<AgxDisplay> { Some(self.monitor.clone()) }
        fn set_mode(&mut self, mode: AgxMode) -> Result<AgxModeChange, String> {
            self.asked.push(mode);
            let answer = self.script.pop_front().expect("the display was asked once too often");
            match answer {
                Ok(AgxModeChange::Pending) => {}
                Ok(AgxModeChange::Applied) => {
                    self.monitor.active = mode;
                    self.monitor.period_ns = 1_000_000_000_000 / u64::from(mode.2);
                    self.monitor.generation += 1;
                    if let Some(buffers) = self.resized.take() { self.buffers = buffers; }
                }
                Err(_) => self.monitor.generation += 1,
            }
            answer
        }
    }

    pub(crate) fn fb(index: u64, gpu_va: u64, width: u32) -> AgxFramebuffer {
        AgxFramebuffer { pa: 0x8000_0000 + index * 0x10_0000, gpu_va: gpu_va + index * 0x10_0000, width, height: 64,
            stride: width * 4, format: PixelFormat::B8G8R8A8Unorm }
    }

    pub(crate) fn window() -> Id { Id::new(0, 1) }

    pub(crate) type TestCore = Core<Peer, Peer, Peer, Display>;

    /// The GPU, and a 1080p60 monitor over two 64x64 buffers.
    fn parts(peer: &Peer, script: impl IntoIterator<Item = Result<AgxModeChange, String>>) -> (AgxDevice<Peer, Peer, Peer>, Display) {
        let levels = [PerfLevel::default(), PerfLevel { freq_a_mhz: 338, freq_b_mhz: 618, core_mv: 640, sram_mv: 700,
            relative_a: 35, relative_b: 60, index_a: 1, index_b: 2 }];
        let cfg = BootConfig { revision: 0x11, period_ms: 4, max_power_mw: 10000, base_pstate: 1, levels: &levels,
            meta_sw_interrupt: 0x3_8101_4248, active_mcc: 3, entropy: 7, policy: ThermalPolicy::g16_default(4, None) };
        let device = AgxDevice::boot(peer.clone(), peer.clone(), peer.clone(), TT, TT + UAT_PAGE_SIZE, &cfg, 2).unwrap();
        let monitor = AgxDisplay { generation: 3, monitor: "MKP HDMI".into(), fingerprint: 0x1234_5678_9abc_def0, active: HD60,
            native: Some(UHD60), modes: vec![UHD60, HD120, HD60], period_ns: 16_666_666 };
        let display = Display { buffers: vec![fb(0, DATA, 64), fb(1, DATA, 64)], monitor, script: script.into_iter().collect(),
            asked: Vec::new(), resized: None, free: VecDeque::new(), presented: Vec::new(), released: Vec::new(), lost: 0 };
        (device, display)
    }

    /// A core over [`parts`]; session 7 has the display, and a direct window on it.
    pub(crate) fn core(peer: &Peer, script: impl IntoIterator<Item = Result<AgxModeChange, String>>) -> TestCore {
        let (device, display) = parts(peer, script);
        let mut core = Core::new(device, display).unwrap();
        core.active_session = Some(7);
        core.direct_windows.push((7, window()));
        core
    }

    pub(crate) fn guest_device(peer: &Peer) -> Arc<Shared<Peer,Peer,Peer,impl AgxScanoutTarget>> {
        Arc::new(Shared { core: Mutex::new(core(peer, [])), beat: Beat::new(None),
            display: AtomicU64::new(0), completion_irq: AtomicBool::new(false), news: AtomicBool::new(false) })
    }

    pub(crate) fn mode(text: &str) -> DisplayCommand {
        DisplayCommand::Mode { name: DISPLAY_OUTPUT.into(), mode: Some(text.into()) }
    }

    fn native() -> DisplayCommand {
        DisplayCommand::Mode { name: DISPLAY_OUTPUT.into(), mode: None }
    }

    /// The display answers published so far: `(session, request, refusal)`.
    pub(crate) fn answers(core: &mut TestCore) -> Vec<(u32, u64, Option<String>)> {
        std::mem::take(&mut core.done).into_iter().map(|done| match done {
            Done::Display { sid, req, refused, .. } => (sid, req, refused),
            _ => panic!("only display answers are expected"),
        }).collect()
    }

    fn refusal(answer: &(u32, u64, Option<String>)) -> &str {
        answer.2.as_deref().expect("a refusal")
    }

    #[test]
    fn a_paced_window_hears_one_beat_per_display_tick_and_a_still_vsync_is_reported() {
        let _clock = CLOCK.lock().unwrap_or_else(|p| p.into_inner());
        let period = display_period_ns();
        let count = Arc::new(AtomicU64::new(1));
        let seen = count.clone();
        let beat = Beat::new(Some(Arc::new(move || Some((seen.load(Ordering::Relaxed), 1_000)))));

        // Frames the GPU retires before the next tick wait for it: the pump's beat brings it.
        assert_eq!((beat.presented(2_000, true), beat.due()), (None, None), "nobody asked");
        beat.want();
        let first = beat.presented(2_000, true).expect("the first frame beats at once");
        assert_eq!((first, beat.due()), (1_000 + period, None), "one beat for one request");
        beat.want();
        for now in [2_001, first / 2, first - 1] {
            assert_eq!(beat.presented(now, true), None, "a frame retired at {now}, before the tick");
        }
        assert_eq!(beat.due(), Some(first));
        assert_eq!(beat.presented(first, true), Some(first + period), "on the grid, the next tick is still ahead");
        assert_eq!(beat.presented(first + 1, false), Some(first + period), "a window the pump does not beat hears every frame");

        // A VSync count that stands still while frames reach the display is news once, and
        // so is its moving again. The beat keeps the old grid meanwhile.
        let t0 = 10_000;
        assert_eq!(beat.watch_vsync(t0), None);
        assert_eq!(beat.watch_vsync(t0 + VSYNC_STALL_NS - 1), None);
        assert_eq!(beat.watch_vsync(t0 + VSYNC_STALL_NS), Some(VsyncNews::Stalled { count: 1, for_ns: VSYNC_STALL_NS }));
        assert_eq!(beat.watch_vsync(t0 + 4 * VSYNC_STALL_NS), None);
        let late = t0 + 4 * VSYNC_STALL_NS;
        assert_eq!(beat.after(late), 1_000 + ((late - 1_000) / period + 1) * period);
        count.store(2, Ordering::Relaxed);
        assert_eq!(beat.watch_vsync(t0 + 5 * VSYNC_STALL_NS), Some(VsyncNews::Moving { count: 2, after_ns: 5 * VSYNC_STALL_NS }));
        assert_eq!(beat.watch_vsync(t0 + 5 * VSYNC_STALL_NS + 1), None);
        assert_eq!(Beat::new(None).watch_vsync(9 * VSYNC_STALL_NS), None, "no clock, nothing to watch");
    }

    #[test]
    fn a_static_desktop_leaves_the_pump_and_the_worker_no_deadline() {
        struct Watched;
        impl AgxInputPoller for Watched {
            fn poll_events(&mut self, _: &mut [AgxInputEvent]) -> usize { 0 }
            fn poll_every_ns(&self) -> Option<u64> { Some(5_000_000_000) }
        }
        let _clock = CLOCK.lock().unwrap_or_else(|p| p.into_inner());
        let peer = Peer::new();
        let (device, display) = parts(&peer, []);
        let mut backend = AgxBackend::new(device, display).unwrap();
        // The pump's side of a backend with a worker: the mock's queue is not the pump's to turn.
        let stop = Arc::new(AtomicBool::new(false));
        backend.worker = Some(Worker { stop, thread: None });
        let ask = |backend: &mut AgxBackend<_, _, _, _>, sid, id| Gpu::os(backend, sid, exec::OsCmd::FrameRequest { id });
        Hal::new().with_world(|world| {
            let sid = world.open_session(0, 0, false, 1.0);
            assert!(!ask(&mut backend, sid, window()), "a window the display does not pace is answered at once");
            (backend.active_session, backend.input_window) = (Some(sid), Some(window()));
            backend.with_core(|c| { c.active_session = Some(sid); c.direct_windows = vec![(sid, window())]; });
            for _ in 0..3 {
                backend.step(world, sid);
                assert_eq!(backend.next_due(world, sid), None, "nothing asked for, nothing due");
            }
            assert!(ask(&mut backend, sid, window()));
            assert!(backend.next_due(world, sid).is_some_and(|due| due <= world.now()), "an idle display beats at once");
            backend.step(world, sid);
            assert_eq!(backend.next_due(world, sid), None, "the beat was given");
            assert!(ask(&mut backend, sid, window()));
            assert!(backend.next_due(world, sid).is_some_and(|due| due > 0 && due <= world.now() + display_period_ns()));
            // A board that watches the pump gets its slow poll, and no more.
            backend.shared.beat.take(u64::MAX);
            backend.input = Box::new(Watched);
            backend.step(world, sid);
            assert_eq!(backend.next_due(world, sid), Some(backend.polled_ns + 5_000_000_000));
        });
        backend.before_exit();

        let beat = Beat::new(None);
        assert_eq!(worker_wait(true, false, true, &beat, 0), None, "at rest the worker parks until it is woken");
        assert_eq!(worker_wait(true, false, false, &beat, 0), Some(display_period_ns()), "without an interrupt it looks");
        assert_eq!(worker_wait(true, true, true, &beat, 0), Some(BUSY_POLL_NS), "no interrupt announces this");
        assert!(worker_wait(false, false, true, &beat, 0).is_some_and(|ns| ns <= IRQ_SAFETY_NS));
        let mut core = self::core(&Peer::new(), []);
        assert!(core.at_rest());
        core.monitor_owed = Some(MonitorPicture::Desktop);
        assert!(!core.busy() && !core.at_rest(), "a picture the monitor is owed waits for a buffer");
        core.monitor_owed = None;
        core.before_exit();
    }

    #[test]
    fn display_requests_are_refused_without_touching_the_display() {
        let _clock = CLOCK.lock().unwrap_or_else(|p| p.into_inner());
        let peer = Peer::new();
        let mut core = core(&peer, []);
        // Session 8 has a direct window too, but not the display.
        core.direct_windows.push((8, window()));
        core.display_command(8, 6, mode("1920x1080@120"));
        core.display_command(8, 7, DisplayCommand::Virtual(Some(makepad_hal::direct::VirtualDisplay::parse("128x64@60", "off").unwrap())));
        let got = answers(&mut core);
        assert_eq!(got.iter().map(|a| (a.0, a.1)).collect::<Vec<_>>(), [(8, 6), (8, 7)]);
        assert!(got.iter().all(|a| refusal(a).contains("does not own the display")));
        core.display_command(9, 1, mode("1920x1080@120"));
        core.display_command(7, 2, DisplayCommand::Mode { name: "DP-1".into(), mode: None });
        core.display_command(7, 3, mode("1280x720"));
        core.display_command(7, 4, DisplayCommand::Source(DISPLAY_OUTPUT.into()));
        core.display_command(7, 5, mode("1920x1080@60"));
        let got = answers(&mut core);
        assert_eq!(got.iter().map(|a| (a.0, a.1)).collect::<Vec<_>>(), [(9, 1), (7, 2), (7, 3), (7, 4), (7, 5)]);
        assert!(refusal(&got[0]).contains("does not own the display"));
        assert!(refusal(&got[1]).contains("DP-1"));
        assert!(refusal(&got[2]).contains("does not offer 1280x720"));
        assert!(refusal(&got[3]).contains("only its mode"));
        assert_eq!(got[4].2, None, "the mode already on screen is granted as it is");
        core.service();
        assert!(core.scanout.asked.is_empty() && core.mode_change.is_none() && core.screen_change.is_none() && core.take_os_geom().is_none());
        core.before_exit();
    }

    #[test]
    fn a_refresh_switch_keeps_the_buffers_and_retimes_the_display_clock() {
        let _clock = CLOCK.lock().unwrap_or_else(|p| p.into_inner());
        let peer = Peer::new();
        let mut core = core(&peer, [Ok(AgxModeChange::Pending), Ok(AgxModeChange::Applied)]);
        let buffers = core.buffers.clone();
        assert_eq!(display_period_ns(), 16_666_666, "the monitor's mode paces the clock from the start");
        core.display_command(7, 41, mode("1920x1080@120"));
        assert!(core.done.is_empty() && core.busy(), "answered when the display has settled");
        core.display_command(7, 42, native());
        assert!(refusal(&answers(&mut core)[0]).contains("another mode change"));
        core.service();
        assert_eq!(core.scanout.asked, [HD120]);
        assert!(core.done.is_empty() && core.mode_change.is_some(), "the display is still switching");
        core.service();
        assert_eq!(answers(&mut core), [(7, 41, None)]);
        assert_eq!(core.scanout.asked, [HD120, HD120]);
        assert_eq!((&core.buffers, buffers.iter().all(|fb| peer.mapped(fb.gpu_va))), (&buffers, true), "no swapchain change for a refresh switch");
        assert_eq!(core.monitor.as_ref().map(|m| (m.active, m.generation)), Some((HD120, 4)));
        assert_eq!(display_period_ns(), 1_000_000_000_000 / 119_880);
        assert!(core.owes_geom());
        let geom = core.take_os_geom().expect("the window is told the new display");
        assert_eq!((&geom.windows[..], geom.display, geom.changed), (&[(7, window(), false)][..], (64, 64), true));
        let (generation, inventory) = geom.inventory.expect("the monitor is listed");
        let output = DisplayInventory::read(&inventory).unwrap().snapshot.outputs.remove(0);
        assert_eq!((generation, output.refresh_hz, output.pci.as_deref()), (4, 119.88, Some(DISPLAY_BUS)));
        assert!(core.take_os_geom().is_none() && !core.busy());
        core.before_exit();
    }

    #[test]
    fn a_mode_the_display_refuses_leaves_everything_as_it_was() {
        let _clock = CLOCK.lock().unwrap_or_else(|p| p.into_inner());
        let peer = Peer::new();
        let refused = "the display refused the mode; the previous mode was restored";
        let mut core = core(&peer, [Ok(AgxModeChange::Pending), Err(refused.into())]);
        let buffers = core.buffers.clone();
        core.display_command(7, 43, native());
        core.service();
        core.service();
        assert_eq!(answers(&mut core), [(7, 43, Some(refused.into()))]);
        assert_eq!(core.scanout.asked, [UHD60, UHD60]);
        assert_eq!((&core.buffers, core.monitor.as_ref().map(|m| m.active)), (&buffers, Some(HD60)));
        assert_eq!(display_period_ns(), 16_666_666);
        assert!(core.fault.is_none() && core.mode_change.is_none());
        core.before_exit();
    }

    #[test]
    fn a_resolution_switch_adopts_the_new_swapchain_and_reuses_the_old_one() {
        let _clock = CLOCK.lock().unwrap_or_else(|p| p.into_inner());
        let peer = Peer::new();
        let mut core = core(&peer, [Ok(AgxModeChange::Applied)]);
        let narrow = core.buffers.clone();
        let wide = vec![fb(2, LATER_VA, 128), fb(3, LATER_VA, 128)];
        core.scanout.resized = Some(wide.clone());
        core.commands.push(true, Command::Finish { sid: 7, target: window(), kind: target::WINDOW, frame: 5, queued_ns: 0,
            cancelled: false });
        core.display_command(7, 44, native());
        core.service();
        assert_eq!(answers(&mut core), [(7, 44, None)], "the switch goes before the frame queued behind it");
        assert_eq!((&core.buffers, core.display.width(), core.display.height()), (&wide, 128, 64));
        assert!(wide.iter().all(|fb| peer.mapped(fb.gpu_va)) && !narrow.iter().any(|fb| peer.mapped(fb.gpu_va)));
        let geom = core.take_os_geom().unwrap();
        assert_eq!((&geom.windows[..], geom.display, geom.changed), (&[(7, window(), false)][..], (128, 64), true));
        core.service();
        assert!(matches!(core.done[..], [Done::Frame { frame: 5, presented: None, .. }]), "the frame still finishes, unpresented");
        core.done.clear();

        // Back to the first size: its buffers map again at their addresses.
        core.scanout.script.push_back(Ok(AgxModeChange::Applied));
        core.scanout.resized = Some(narrow.clone());
        core.display_command(7, 45, mode("1920x1080@60"));
        core.service();
        assert_eq!(answers(&mut core), [(7, 45, None)]);
        assert_eq!((&core.buffers, core.display.width()), (&narrow, 64));
        assert!(narrow.iter().all(|fb| peer.mapped(fb.gpu_va)) && !wide.iter().any(|fb| peer.mapped(fb.gpu_va)));
        assert!(core.fault.is_none());
        core.before_exit();
    }

    #[test]
    fn a_swapchain_the_gpu_cannot_take_is_undone() {
        let _clock = CLOCK.lock().unwrap_or_else(|p| p.into_inner());
        let peer = Peer::new();
        let mut core = core(&peer, [Ok(AgxModeChange::Applied), Ok(AgxModeChange::Pending), Ok(AgxModeChange::Applied)]);
        let good = core.buffers.clone();
        core.scanout.resized = Some(vec![fb(2, LATER_VA, 128)]);
        core.display_command(7, 46, native());
        core.service();
        assert!(core.done.is_empty(), "no answer before the previous mode is back");
        assert_eq!((core.mode_change.as_ref().map(|c| c.mode), &core.buffers), (Some(HD60), &good));
        core.scanout.resized = Some(good.clone());
        core.service();
        core.service();
        let got = answers(&mut core);
        assert!(refusal(&got[0]).contains("at least two scanout buffers"), "{got:?}");
        assert_eq!(core.scanout.asked, [UHD60, HD60, HD60]);
        assert_eq!((&core.buffers, core.monitor.as_ref().map(|m| m.active)), (&good, Some(HD60)));
        assert!(core.fault.is_none() && core.mode_change.is_none());
        core.before_exit();

        // A swapchain the GPU cannot map is undone too: the previous buffers stay mapped.
        let peer = Peer::new();
        let mut core = self::core(&peer, [Ok(AgxModeChange::Applied), Ok(AgxModeChange::Pending), Ok(AgxModeChange::Applied)]);
        let good = core.buffers.clone();
        let reserved = vec![fb(2, LATER_VA, 128), fb(0, UAT_PAGE_SIZE, 128)];
        core.scanout.resized = Some(reserved.clone());
        core.display_command(7, 48, native());
        core.service();
        assert_eq!(core.buffers, good);
        for fb in &good { assert!(peer.mapped(fb.gpu_va), "previous buffer {:#x} mapped again", fb.gpu_va); }
        assert!(!peer.mapped(reserved[0].gpu_va), "the buffer mapped before the failure is unmapped");
        core.scanout.resized = Some(good.clone());
        core.service();
        core.service();
        let got = answers(&mut core);
        assert!(refusal(&got[0]).contains("reserved GPU window"), "{got:?}");
        assert!(core.fault.is_none() && core.mode_change.is_none());
        core.before_exit();

        // The previous mode does not come back either: the renderer stops and says so.
        let peer = Peer::new();
        let mut lost = self::core(&peer, [Ok(AgxModeChange::Applied), Err("the previous mode did not come back".into())]);
        lost.scanout.resized = Some(vec![fb(2, LATER_VA, 128)]);
        lost.display_command(7, 47, native());
        lost.service();
        lost.service();
        assert!(lost.fault.as_deref().is_some_and(|e| e.contains("could not be restored")), "{:?}", lost.fault);
        assert!(matches!(&lost.done[..], [Done::Display { req: 47, refused: Some(_), .. }, Done::DeviceLost]));
        lost.before_exit();
    }
}
