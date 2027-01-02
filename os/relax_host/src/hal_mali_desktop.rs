//! Head 1: the window manager's desktop, beside the app on the panel (head 0).
//!
//! The WM launched as a domain next to the boot app gets a head of its own on the same
//! `MaliDevice` and GPU worker: linear BGRA8888 render targets the worker allocates on first
//! use, published to the screen encoder (`DesktopScanout`) and scaled onto HDMI-A-1 while a
//! monitor is plugged. It draws only when the WM asks for a frame, so an idle desktop costs no
//! GPU time; while it draws, the heads share the GPU (`Turns`) and the panel's app is paced to
//! 30 Hz to leave it time (`PanelClock`).
//! Desk Link input reaches it alone, through its own queue; the panel's touch never does.

use super::*;
use crate::wm_scanout::{DesktopFrame, DesktopScanout};
use input_queue::{InputQueue, InputRecord};
use makepad_hal::direct::{fit_render_size, single_screen_snapshot, VirtualDisplay, VirtualPanels};
use makepad_hal::{input, RawEvent};
use rk3399_display::multi_head::HdmiOutputMode;
use makepad_os_wm::input::{keycode, keycode_to_ascii, EvdevEvent, EvdevTranslator, SCROLL_UNITS_PER_NOTCH};
use makepad_os_wm::surface::{WmInputEvent, WM_EV_KEY, WM_EV_POINTER_BUTTON, WM_EV_POINTER_MOVE, WM_EV_SCROLL};

#[path = "hal_agx/input_queue.rs"]
mod input_queue;

/// The desktop's size before a monitor or a virtual display defines one.
pub const DESKTOP_DEFAULT: [u32; 2] = [1280, 720];
/// The largest desktop head 1 renders (for a monitor or virtual display); larger modes are drawn at this size and scaled.
pub const DESKTOP_MAX: [u32; 2] = [1920, 1080];
/// Rows start on a GPU cache line.
const STRIDE_ALIGN: u32 = 64;
const DEFAULT_REFRESH_MHZ: u32 = 60_000;
/// A desktop nobody has seen for this long beats slowly: often enough that a viewer finds a
/// picture and the WM's own work goes on, at no cost worth counting.
const UNWATCHED_AFTER_NS: u64 = 5_000_000_000;
const UNWATCHED_PERIOD_NS: u64 = 1_000_000_000;
/// How soon a slowed or resting head notices that it is seen again.
pub(super) const LOOK_NS: u64 = 100_000_000;
/// Viewer records queued before pointer and wheel motion start to merge (no press is lost).
const REMOTE_SOFT_CAP: usize = 1024;

/// A head of the display: the panel (DSI-1) or the desktop (HDMI-A-1 / the virtual display).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(super) enum Head {
    #[default]
    Panel,
    Desktop,
}

impl Head {
    pub(super) const fn index(self) -> usize {
        self as usize
    }
}

fn live_mode(hdmi: Option<&HdmiReport>) -> Option<HdmiModeSummary> {
    hdmi.filter(|r| r.connected && r.live).and_then(|r| r.active)
}

/// The size and refresh (mHz) the desktop draws at: the virtual display while one is asked
/// for, else the HDMI monitor's mode, else `DESKTOP_DEFAULT`.
pub(super) fn desktop_mode(hdmi: Option<&HdmiReport>, virtual_display: Option<VirtualDisplay>) -> ([u32; 2], u32) {
    if let Some(v) = virtual_display {
        return (fit_render_size([v.width, v.height], DESKTOP_MAX), v.refresh_mhz.max(1));
    }
    match live_mode(hdmi) {
        Some(m) => (fit_render_size([m.width, m.height], DESKTOP_MAX), m.refresh_mhz.max(1)),
        None => (DESKTOP_DEFAULT, DEFAULT_REFRESH_MHZ),
    }
}

/// The desktop has HDMI-A-1. The user may give it to the scope instead (or switch it off): the
/// panel's picture then goes there, whether or not there is a desktop.
pub(super) fn desktop_has_hdmi(hdmi: Option<&HdmiReport>) -> bool {
    hdmi.is_some_and(|r| r.output_mode == HdmiOutputMode::MakepadOsDesktop)
}

/// The panel's input while it is dark: keys still work, but a new touch only lights the panel, for
/// nobody sees what it would hit. A touch from before the dark still ends. Moves the events that
/// go on to the front; their count, and whether a touch began.
pub(super) fn input_in_the_dark(evs: &mut [VirtioInputEvent]) -> (usize, bool) {
    let (mut kept, mut touched) = (0, false);
    for i in 0..evs.len() {
        let ev = &evs[i];
        let goes_on = match (ev.event_type, ev.code) {
            (EV_ABS, ABS_MT_TRACKING_ID) if ev.value >= 0 => { touched = true; false }
            (EV_KEY, BTN_TOUCH) if ev.value != 0 => { touched = true; false }
            (EV_ABS, code) => matches!(code, ABS_MT_SLOT | ABS_MT_TRACKING_ID),
            _ => true,
        };
        if goes_on {
            evs.swap(kept, i);
            kept += 1;
        }
    }
    (kept, touched)
}

/// HDMI-A-1 shows the desktop: a monitor is driven and no virtual display turned it off.
pub(super) fn hdmi_shows_desktop(hdmi: Option<&HdmiReport>, virtual_display: Option<VirtualDisplay>) -> bool {
    live_mode(hdmi).is_some() && virtual_display.is_none_or(|v| v.panels == VirtualPanels::Mirror)
}

/// The desktop's inventory: HDMI-A-1 while plugged and the virtual display while one is
/// asked for, never the panel. Its one screen has the size the desktop draws at.
pub(super) fn desktop_snapshot(hdmi: Option<&HdmiReport>, virtual_display: Option<VirtualDisplay>) -> LinuxDisplaySnapshot {
    let (size, _) = desktop_mode(hdmi, virtual_display);
    let mut snap = single_screen_snapshot(hdmi_output(hdmi).into_iter().collect(), virtual_display);
    for screen in &mut snap.screens {
        [screen.width, screen.height] = size;
    }
    snap.paced_by = snap.screens.first().map(|s| s.optimise_for.clone());
    snap
}

/// What a request of the desktop does.
#[derive(Debug, PartialEq)]
pub(super) enum DesktopRequest {
    /// Send this HDMI mode (`None`: automatic) to the kernel.
    Hdmi(Option<(u32, u32, Option<u32>)>),
    /// The virtual display changed: tell every window the new inventory.
    Virtual(Option<VirtualDisplay>),
    Nothing,
}

pub(super) fn desktop_request(command: &DisplayCommand, hdmi: Option<&HdmiReport>, current: Option<VirtualDisplay>) -> Result<DesktopRequest, String> {
    if let Some(asked) = VirtualDisplay::requested(command, current) {
        return asked.map(|v| if v == current { DesktopRequest::Nothing } else { DesktopRequest::Virtual(v) });
    }
    match command {
        DisplayCommand::Mode { name, .. } if name == LCD_OUTPUT => Err(format!("{LCD_OUTPUT} is the scope's panel, not the desktop's")),
        DisplayCommand::Mode { .. } => match display_request(command, hdmi)? {
            Some(mode) => Ok(DesktopRequest::Hdmi(mode)),
            None => Ok(DesktopRequest::Nothing),
        },
        DisplayCommand::Source(name) if desktop_snapshot(hdmi, current).screen_of(name).is_some() => Ok(DesktopRequest::Nothing),
        DisplayCommand::Source(name) => Err(format!("the desktop shows one screen here, not {name:?}")),
        _ => Err(format!("the desktop shows one screen here: only {HDMI_OUTPUT}'s mode and the virtual display can be changed")),
    }
}

/// The desktop as the UI thread sees it.
pub(super) struct DesktopHead {
    pub(super) sid: u32,
    /// Its top-level windows, placed full screen; `true` once one heard its first geometry.
    pub(super) windows: Vec<(Id, bool)>,
    pub(super) geom_dirty: bool,
    pub(super) size: [u32; 2],
    pub(super) refresh_mhz: u32,
    /// The WM asked for a frame (`OsCmd::FrameRequest`): the next tick beats it.
    pub(super) requested: bool,
    pub(super) next_tick: u64,
    /// Its last frame found no free HDMI buffer: HDMI-A-1 shows an older one.
    pub(super) mirror_due: bool,
    /// Whether HDMI-A-1 shows it.
    pub(super) on_hdmi: bool,
    /// Nobody saw it when it last looked: it beats once in `UNWATCHED_PERIOD_NS`.
    pub(super) unwatched: bool,
    /// Its next beat; while `unwatched` it looks for a viewer (`next_tick`) until then.
    beat_at: u64,
    /// The encoder's reads at the last look, and when someone last watched.
    reads: u64,
    watched_at: Option<u64>,
    /// When its last frame was done.
    pub(super) drew: Option<u64>,
    pub(super) retained: Option<WindowKey>,
    records: Vec<RemoteRecord>,
    translator: EvdevTranslator,
    events: Vec<WmInputEvent>,
    pointer: [i32; 2],
    held_keys: [bool; keycode::UNKNOWN as usize],
    /// The queue's fold counters last logged.
    folded: (u64, u64),
}

impl DesktopHead {
    pub(super) fn new(sid: u32, (size, refresh_mhz): ([u32; 2], u32)) -> Self {
        Self {
            sid, windows: Vec::new(), geom_dirty: false, size, refresh_mhz,
            requested: false, next_tick: 0, mirror_due: false, on_hdmi: false, unwatched: false, beat_at: 0, reads: 0, watched_at: None, drew: None, retained: None, records: Vec::new(),
            // A first report at the origin must still move the pointer there.
            translator: EvdevTranslator::new(-1, -1), events: Vec::new(), pointer: [0; 2],
            held_keys: [false; keycode::UNKNOWN as usize], folded: (0, 0),
        }
    }

    pub(super) fn mode_changed(&self, (size, refresh_mhz): ([u32; 2], u32)) -> bool {
        (size, refresh_mhz) != (self.size, self.refresh_mhz)
    }

    pub(super) fn period_ns(&self) -> u64 {
        1_000_000_000_000 / u64::from(self.refresh_mhz.max(1))
    }

    /// Follows who sees the desktop: HDMI-A-1 (`on_hdmi`) or the screen encoder, which has read a
    /// frame lately. The first frame after a pause is due at once.
    pub(super) fn watch(&mut self, on_hdmi: bool, reads: u64, now: u64) {
        // What it drew last goes onto a monitor that comes to show it.
        self.mirror_due |= !std::mem::replace(&mut self.on_hdmi, on_hdmi) && on_hdmi && self.drew.is_some();
        if on_hdmi || std::mem::replace(&mut self.reads, reads) != reads || self.watched_at.is_none() {
            self.watched_at = Some(now);
        }
        let unwatched = self.watched_at.is_some_and(|at| now.saturating_sub(at) >= UNWATCHED_AFTER_NS);
        if std::mem::replace(&mut self.unwatched, unwatched) && !unwatched {
            self.next_tick = now;
        } else if unwatched && now < self.beat_at {
            self.next_tick = self.beat_at.min(now + LOOK_NS);
        }
    }

    /// It beats now; when it is next due.
    pub(super) fn beat(&mut self, now: u64) -> u64 {
        if !self.unwatched { return now.saturating_add(self.period_ns()); }
        self.beat_at = now + UNWATCHED_PERIOD_NS;
        now + LOOK_NS
    }

    /// Places the desktop's top-level windows full screen at its render size (1:1, dpi 1).
    pub(super) fn flush_geom(&mut self, world: &mut World) {
        if !std::mem::take(&mut self.geom_dirty) { return }
        let [w, h] = self.size.map(f64::from);
        let rect = [0.0, 0.0, w as f32, h as f32];
        let refresh_hz = (f64::from(self.refresh_mhz) / 1000.0) as f32;
        for (id, told) in &mut self.windows {
            world.window_geom(self.sid, *id, rect, 1.0, window_state::FULLSCREEN);
            let Some(s) = world.session_mut(self.sid) else { return };
            s.events.chrome(*id, 0.0, 0.0, 0.0, 0.0, false);
            s.events.geom(*id, 0.0, 0.0, w, h, 1.0, window_state::FULLSCREEN);
            s.events.display(*id, 1.0, refresh_hz);
            if !std::mem::replace(told, true) {
                s.events.focus(*id, true);
                s.events.frame_ready(*id, 0);
            }
        }
    }

    /// Feeds the viewers' queued evdev records through the WM's translator to the desktop's
    /// first window. Returns `false` while the queue was busy (try again on the next turn).
    pub(super) fn deliver_remote_input(&mut self, remote: &RemoteInput, world: &mut World, now: u64) -> bool {
        let Some(folded) = remote.take(&mut self.records) else { return false };
        if folded != self.folded {
            self.folded = folded;
            eprintln!("[hal-mali] desktop input behind: {} records coalesced, {} autorepeats dropped", folded.0, folded.1);
        }
        // The WM has already converted the viewer's absolute axes to pixels.
        // A 2^16 extent makes the translator's 16-bit ABS conversion the identity.
        for r in self.records.drain(..) {
            self.translator.feed(EvdevEvent::new(r.kind, r.code, r.value), 1 << 16, 1 << 16, &mut self.events);
        }
        let window = self.windows.first().map(|w| w.0);
        let live = world.session_mut(self.sid).filter(|s| !s.closing).is_some_and(|s| {
            s.events.set_time(now);
            window.is_some_and(|id| s.windows.get(self.sid, id).is_ok())
        });
        let (Some(window), true) = (window, live) else {
            self.events.clear();
            return true;
        };
        let [w, h] = self.size;
        // Desk Link's positive vertical delta scrolls up. HAL points run down.
        let unit = 40.0 / f64::from(SCROLL_UNITS_PER_NOTCH);
        for ev in self.events.drain(..) {
            // The wire and the WM use the HAL's low four modifier bits.
            let flags = (ev.mods & (input::MOD_SHIFT | input::MOD_CONTROL | input::MOD_ALT | input::MOD_LOGO)) | input::MOD_INJECTED;
            if ev.kind == WM_EV_POINTER_MOVE {
                self.pointer = [ev.a, ev.b];
            }
            let x = f64::from(self.pointer[0].clamp(0, w as i32 - 1));
            let y = f64::from(self.pointer[1].clamp(0, h as i32 - 1));
            let (event, text) = match ev.kind {
                WM_EV_POINTER_MOVE => (RawEvent::mouse_move(window, x, y, 0.0, 0.0, flags), None),
                WM_EV_POINTER_BUTTON => {
                    let Some(mask) = 1u32.checked_shl(ev.a as u32).filter(|_| ev.a >= 0) else { continue };
                    let event = if ev.b != 0 { RawEvent::mouse_down(window, x, y, mask, flags) } else { RawEvent::mouse_up(window, x, y, mask, flags) };
                    (event, None)
                }
                WM_EV_KEY => {
                    let key = ev.a as u32;
                    let Some(held) = self.held_keys.get_mut(key as usize) else { continue };
                    if ev.b != 0 {
                        let repeat = std::mem::replace(held, true);
                        (RawEvent::key_down(window, key, repeat, flags), keycode_to_ascii(key, ev.mods))
                    } else if std::mem::replace(held, false) {
                        (RawEvent::key_up(window, key, flags), None)
                    } else {
                        continue;
                    }
                }
                WM_EV_SCROLL => (RawEvent::scroll(window, x, y, f64::from(ev.a) * unit, -f64::from(ev.b) * unit, flags, false, input::scroll::NONE), None),
                _ => continue,
            };
            world.window_event(self.sid, event, &[]);
            if let Some(ch) = text {
                let mut bytes = [0; 4];
                let typed = RawEvent::text(window, input::text::TYPED, Default::default(), input::MOD_INJECTED);
                world.window_event(self.sid, typed, ch.encode_utf8(&mut bytes).as_bytes());
            }
        }
        true
    }
}

/// One evdev record of a viewer, as `mkp_input_inject` takes it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct RemoteRecord {
    kind: u16,
    code: u16,
    value: i32,
}

impl InputRecord for RemoteRecord {
    fn parts(&self) -> (u16, u16, i32) {
        (self.kind, self.code, self.value)
    }

    fn with_value(self, value: i32) -> Self {
        Self { value, ..self }
    }
}

/// Desk Link input for the desktop alone: the viewers' threads queue evdev records, the
/// desktop's turn takes them. Without a desktop head nothing is queued.
pub struct RemoteInput {
    queue: Mutex<InputQueue<RemoteRecord>>,
    desktop: AtomicU32,
}

/// The live desktop head's viewer input.
pub static WM_REMOTE_INPUT: RemoteInput = RemoteInput::new();

impl Default for RemoteInput {
    fn default() -> Self {
        Self::new()
    }
}

impl RemoteInput {
    pub const fn new() -> Self {
        Self { queue: Mutex::new(InputQueue::new(REMOTE_SOFT_CAP)), desktop: AtomicU32::new(0) }
    }

    /// Queues one record. Returns the desktop's session when the record completes a report
    /// (it is due a turn), else `None`.
    pub fn push(&self, kind: u16, code: u16, value: i32) -> Option<u32> {
        let sid = self.desktop.load(Ordering::Acquire);
        if sid == 0 { return None }
        self.queue.lock().unwrap_or_else(|e| e.into_inner()).push(RemoteRecord { kind, code, value });
        (kind == EV_SYN && code == SYN_REPORT).then_some(sid)
    }

    pub(super) fn attach(&self, sid: u32) {
        self.clear();
        self.desktop.store(sid, Ordering::Release);
    }

    pub(super) fn detach(&self, sid: u32) {
        if self.desktop.compare_exchange(sid, 0, Ordering::AcqRel, Ordering::Acquire).is_ok() {
            self.clear();
        }
    }

    fn clear(&self) {
        let mut queue = self.queue.lock().unwrap_or_else(|e| e.into_inner());
        while queue.pop_front().is_some() {}
    }

    /// Moves every queued record to `out` and answers the queue's fold counters; `None` while
    /// a viewer thread holds the queue.
    fn take(&self, out: &mut Vec<RemoteRecord>) -> Option<(u64, u64)> {
        let Ok(mut queue) = self.queue.try_lock() else { return None };
        while let Some(record) = queue.pop_front() {
            out.push(record);
        }
        Some(queue.counters())
    }

    pub(super) fn pending(&self) -> bool {
        self.queue.try_lock().map_or(true, |q| !q.events.is_empty())
    }
}

/// `mkp_input_inject` from the desktop's Desk Link server (the caller is checked to be the WM).
#[cfg(not(test))]
pub fn inject_remote_input(kind: u16, code: u16, value: i32) {
    if let Some(sid) = WM_REMOTE_INPUT.push(kind, code, value) {
        Hal::global().wake_session(sid);
    }
}

/// The desktop's render targets, owned by the GPU worker.
#[derive(Default)]
pub(super) struct DesktopTargets {
    fbs: [Option<FbTarget>; 3],
    size: [u32; 2],
    /// The buffer of the newest published frame.
    front: Option<usize>,
    drawing: Option<usize>,
    /// Buffers of an old size, freed once the encoder no longer reads them.
    retiring: Vec<GpuBuf>,
    pub(super) retained: Option<WindowKey>,
}

impl DesktopTargets {
    /// Picks the buffer the next frame draws into: never the published one, never the one the
    /// encoder reads (it reads at most one), allocating it on first use.
    pub(super) fn begin<M: Mmio, A: GpuAlloc>(&mut self, dev: &mut MaliDevice<M, A>, size: [u32; 2], scanout: &DesktopScanout) -> Result<FbTarget, MaliError> {
        if size != self.size {
            self.retire_all(scanout);
            self.size = size;
        }
        let order = match self.front {
            Some(f) => [(f + 1) % 3, (f + 2) % 3],
            None => [0, 1],
        };
        for idx in order {
            let fb = match self.fbs[idx] {
                Some(fb) => fb,
                None => {
                    let [width, height] = size;
                    let stride_bytes = (width * 4).next_multiple_of(STRIDE_ALIGN);
                    let bytes = stride_bytes as usize * height as usize;
                    let buf = dev.alloc.alloc_gpu(bytes, PAGE_SIZE).ok_or(MaliError::OutOfMemory)?;
                    if let Err(e) = dev.ensure_fb_mapped(buf.pa, bytes) {
                        dev.alloc.free_gpu(buf);
                        return Err(e);
                    }
                    let fb = FbTarget { buf, width, height, stride_bytes, format: ColorTargetFormat::Bgra8888Linear, owned: true };
                    *self.fbs[idx].insert(fb)
                }
            };
            if scanout.begin_draw(fb.buf.pa) {
                self.drawing = Some(idx);
                return Ok(fb);
            }
        }
        Err(MaliError::InvalidArg("no desktop buffer is free of the encoder"))
    }

    pub(super) fn drawing(&self) -> Option<FbTarget> {
        self.fbs[self.drawing?]
    }

    pub(super) fn front(&self) -> Option<FbTarget> {
        self.fbs[self.front?]
    }

    /// Ends the frame begun last: a finished one becomes the published frame.
    pub(super) fn finish(&mut self, ok: bool, frame: u64, present_ns: u64, scanout: &DesktopScanout) {
        let Some(idx) = self.drawing.take() else { return };
        let Some(fb) = self.fbs[idx].filter(|_| ok) else { return };
        self.front = Some(idx);
        scanout.publish(DesktopFrame {
            pa: fb.buf.pa, va: fb.buf.va, len: fb.buf.len, width: fb.width, height: fb.height,
            stride_bytes: fb.stride_bytes, frame, present_ns,
        });
    }

    fn retire_all(&mut self, scanout: &DesktopScanout) {
        scanout.withdraw();
        self.retiring.extend(self.fbs.iter_mut().filter_map(Option::take).map(|fb| fb.buf));
        self.front = None;
        self.drawing = None;
    }

    /// The desktop closed: nothing is published and its buffers go once they are not read.
    pub(super) fn close(&mut self, scanout: &DesktopScanout) {
        self.retire_all(scanout);
        self.size = [0; 2];
        self.retained = None;
    }

    /// Hands old buffers the encoder no longer reads back to the allocator; `true` when any
    /// went (the caller reclaims their mappings).
    pub(super) fn reap(&mut self, alloc: &mut impl GpuAlloc, scanout: &DesktopScanout) -> bool {
        let before = self.retiring.len();
        self.retiring.retain(|buf| {
            let keep = scanout.is_reading(buf.pa);
            if !keep { alloc.free_gpu(*buf); }
            keep
        });
        self.retiring.len() != before
    }

    pub(super) fn retiring(&self) -> bool {
        !self.retiring.is_empty()
    }

    /// Every buffer the encoder does not read, at shutdown.
    pub(super) fn release(&mut self, alloc: &mut impl GpuAlloc, scanout: &DesktopScanout) {
        self.retire_all(scanout);
        self.reap(alloc, scanout);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use makepad_hal::direct::{DisplayInventory, VIRTUAL_OUTPUT};
    use rk3399_display::multi_head::{HdmiAnswer, PanelPower};

    fn mode(width: u32, height: u32, hz: u32) -> HdmiModeSummary {
        HdmiModeSummary { width, height, refresh_mhz: hz * 1000, preferred: false, drivable: true }
    }

    /// A monitor driven at `active` among `modes`.
    fn monitor(active: HdmiModeSummary, modes: Vec<HdmiModeSummary>) -> HdmiReport {
        HdmiReport {
            generation: 1, output_mode: HdmiOutputMode::MakepadOsDesktop, connected: true, live: true, panel: PanelPower::On, panel_dark: false, fingerprint: 0xd5c, monitor: "Monitor".into(),
            native: Some(active), active: Some(active), edid_modes: modes.len() as u8, modes, status: String::new(), answer: HdmiAnswer::default(),
        }
    }

    #[test]
    fn desktop_rows_start_on_a_cache_line_and_are_published_with_their_padding() {
        use makepad_os_mali::mock::{FakeClock, MockMaliHw};
        let (hw, alloc) = MockMaliHw::new(24 << 20);
        let mut dev = MaliDevice::init(hw, &FakeClock::default(), alloc).unwrap();
        let scanout = DesktopScanout::new();
        for ([width, height], stride) in [([1280, 720], 5120), ([1708, 1080], 6848), ([4, 2], 64)] {
            let mut targets = DesktopTargets::default();
            let fb = targets.begin(&mut dev, [width, height], &scanout).unwrap();
            assert_eq!((fb.width, fb.height, fb.stride_bytes), (width, height, stride));
            assert_eq!(fb.as_texture().row_stride, stride, "LOAD and the HDMI copy sample the padded rows");
            targets.finish(true, 1, 0, &scanout);
            let frame = scanout.try_read().unwrap().frame;
            assert_eq!((frame.width, frame.height, frame.stride_bytes), (width, height, stride));
            assert!(frame.len >= (stride * height) as usize);
            targets.close(&scanout);
        }
    }

    fn virtual_display(mode: &str, panels: &str) -> VirtualDisplay {
        VirtualDisplay::parse(mode, panels).unwrap()
    }

    #[test]
    fn the_desktop_draws_at_the_virtual_display_else_the_monitor_within_the_encoder_bounds() {
        for (viewer, drawn) in [
            ([1280, 720], [1280, 720]),
            ([1920, 1080], [1920, 1080]),
            ([3840, 2160], DESKTOP_MAX),
            ([2560, 1600], [1728, 1080]),
            ([2236, 1570], [1536, 1080]),
            ([1366, 768], [1364, 768]),
            ([1024, 600], [1024, 600]),
            ([800, 2000], [400, 1000]), // half, not the 432x1080 that would just fit
            ([0, 0], [4, 2]),
        ] {
            assert_eq!(fit_render_size(viewer, DESKTOP_MAX), drawn, "a viewer of {viewer:?}");
        }

        let p1080 = mode(1920, 1080, 60);
        let hdmi = monitor(p1080, vec![p1080, mode(1280, 720, 60)]);
        let unplugged = HdmiReport { connected: false, live: false, active: None, ..hdmi.clone() };
        let small = virtual_display("128x64@30", "off");
        assert_eq!(desktop_mode(None, None), (DESKTOP_DEFAULT, 60_000), "headless before the WM asks for a virtual display");
        assert_eq!(desktop_mode(Some(&unplugged), None), (DESKTOP_DEFAULT, 60_000));
        assert_eq!(desktop_mode(Some(&hdmi), None), ([1920, 1080], 60_000));
        assert_eq!(desktop_mode(Some(&hdmi), Some(small)), ([128, 64], 30_000), "the virtual display wins over the monitor");
        let p2160 = mode(3840, 2160, 30);
        assert_eq!(desktop_mode(Some(&monitor(p2160, vec![p2160])), None), (DESKTOP_MAX, 30_000));

        assert!(hdmi_shows_desktop(Some(&hdmi), None));
        assert!(hdmi_shows_desktop(Some(&hdmi), Some(virtual_display("128x64", "mirror"))));
        assert!(!hdmi_shows_desktop(Some(&hdmi), Some(small)), "a virtual display with the panels off");
        assert!(!hdmi_shows_desktop(Some(&unplugged), None));
        assert!(!hdmi_shows_desktop(None, Some(virtual_display("128x64", "mirror"))));
    }

    #[test]
    fn a_desktop_nobody_sees_beats_slowly_and_resumes_at_once() {
        const MS: u64 = 1_000_000;
        let mut d = DesktopHead::new(1, (DESKTOP_DEFAULT, DEFAULT_REFRESH_MHZ));
        let frame = d.period_ns();
        d.watch(false, 0, 1000 * MS);
        assert_eq!(d.beat(1000 * MS), 1000 * MS + frame, "it starts at full rate");
        // Ten seconds of a desktop that always asks for a frame.
        let (mut now, mut beats) = (7000 * MS, Vec::new());
        d.next_tick = now;
        while now < 17_000 * MS {
            d.watch(false, 0, now);
            if now >= d.next_tick {
                beats.push(now);
                d.next_tick = d.beat(now);
            }
            assert!(d.next_tick - now <= LOOK_NS, "it notices a viewer soon");
            now = d.next_tick;
        }
        assert_eq!(beats, (7..17).map(|s| s * 1000 * MS).collect::<Vec<_>>());
        d.watch(false, 1, 17_100 * MS);
        assert_eq!((d.unwatched, d.next_tick, d.mirror_due), (false, 17_100 * MS, false), "a viewer's encoder read a frame");
        assert_eq!(d.beat(17_100 * MS), 17_100 * MS + frame);
        d.watch(false, 1, 23_000 * MS);
        assert!(d.unwatched);
        d.drew = Some(18_000 * MS);
        d.watch(true, 1, 23_100 * MS);
        assert_eq!((d.unwatched, d.mirror_due), (false, true), "the monitor gets its last frame");
        d.mirror_due = false;
        d.watch(true, 1, 60_000 * MS);
        assert_eq!((d.unwatched, d.mirror_due), (false, false));
    }

    #[test]
    fn the_desktop_inventory_lists_hdmi_and_the_virtual_display_but_never_the_panel() {
        let names = |s: &LinuxDisplaySnapshot| s.outputs.iter().map(|o| o.name.clone()).collect::<Vec<_>>();
        let screens = |s: &LinuxDisplaySnapshot| s.screens.iter().map(|s| (s.name.clone(), s.width, s.height, s.primary)).collect::<Vec<_>>();

        let headless = desktop_snapshot(None, None);
        assert!(headless.outputs.is_empty() && headless.screens.is_empty() && headless.paced_by.is_none());

        let p2160 = mode(3840, 2160, 30);
        let hdmi = monitor(p2160, vec![p2160]);
        let plugged = desktop_snapshot(Some(&hdmi), None);
        assert_eq!(names(&plugged), [HDMI_OUTPUT]);
        assert_eq!(plugged.outputs[0].width, 3840, "the row reports the monitor's mode");
        assert_eq!(screens(&plugged), [(HDMI_OUTPUT.to_string(), 1920, 1080, true)], "the screen is the size the desktop draws at");
        assert_eq!(plugged.paced_by.as_deref(), Some(HDMI_OUTPUT));

        let small = virtual_display("128x64@30", "off");
        for snap in [desktop_snapshot(None, Some(small)), desktop_snapshot(Some(&hdmi), Some(small))] {
            assert_eq!(names(&snap)[0], VIRTUAL_OUTPUT);
            assert_eq!(screens(&snap), [(VIRTUAL_OUTPUT.to_string(), 128, 64, true)]);
            assert_eq!((snap.paced_by.as_deref(), snap.virtual_display), (Some(VIRTUAL_OUTPUT), Some(small)));
            assert!(!names(&snap).iter().any(|n| n == LCD_OUTPUT));
        }
        let round = DisplayInventory::read(&desktop_snapshot(Some(&hdmi), Some(small)).pack(1.0)).unwrap();
        assert!(round.snapshot.outputs.iter().all(|o| o.name != LCD_OUTPUT));
    }

    #[test]
    fn the_desktop_changes_hdmi_and_the_virtual_display_and_never_the_panel() {
        let p1080 = mode(1920, 1080, 60);
        let hdmi = monitor(p1080, vec![p1080, mode(1280, 720, 60)]);
        let small = virtual_display("128x64@30", "off");
        let set_mode = |name: &str, mode: Option<&str>| DisplayCommand::Mode { name: name.into(), mode: mode.map(str::to_string) };

        assert!(desktop_request(&set_mode(LCD_OUTPUT, None), Some(&hdmi), None).unwrap_err().contains("scope's panel"));
        assert!(desktop_request(&DisplayCommand::Source(LCD_OUTPUT.into()), Some(&hdmi), None).is_err());
        assert!(desktop_request(&DisplayCommand::Pacing(Default::default()), Some(&hdmi), None).is_err());

        assert_eq!(desktop_request(&set_mode(HDMI_OUTPUT, Some("1280x720@60")), Some(&hdmi), None), Ok(DesktopRequest::Hdmi(Some((1280, 720, Some(60))))));
        assert_eq!(desktop_request(&set_mode(HDMI_OUTPUT, None), Some(&hdmi), None), Ok(DesktopRequest::Hdmi(None)));
        assert!(desktop_request(&set_mode(HDMI_OUTPUT, Some("1280x720@60")), None, None).unwrap_err().contains("not connected"));
        assert_eq!(desktop_request(&DisplayCommand::Source(HDMI_OUTPUT.into()), Some(&hdmi), None), Ok(DesktopRequest::Nothing));

        assert_eq!(desktop_request(&DisplayCommand::Virtual(Some(small)), None, None), Ok(DesktopRequest::Virtual(Some(small))));
        assert_eq!(desktop_request(&DisplayCommand::Virtual(Some(small)), None, Some(small)), Ok(DesktopRequest::Nothing));
        assert_eq!(desktop_request(&DisplayCommand::Virtual(None), None, Some(small)), Ok(DesktopRequest::Virtual(None)));
        let tiny = VirtualDisplay { width: 8, height: 8, ..small };
        assert!(desktop_request(&DisplayCommand::Virtual(Some(tiny)), None, None).is_err());

        let resized = VirtualDisplay { width: 256, height: 128, refresh_mhz: 60_000, panels: VirtualPanels::Off };
        assert_eq!(desktop_request(&set_mode(VIRTUAL_OUTPUT, Some("256x128@60")), None, Some(small)), Ok(DesktopRequest::Virtual(Some(resized))), "the panels setting is kept");
        assert_eq!(desktop_request(&set_mode(VIRTUAL_OUTPUT, None), None, Some(small)), Ok(DesktopRequest::Nothing));
        assert!(desktop_request(&set_mode(VIRTUAL_OUTPUT, Some("256x128")), None, None).is_err(), "no virtual display to resize");
        assert_eq!(desktop_request(&DisplayCommand::Source(VIRTUAL_OUTPUT.into()), None, Some(small)), Ok(DesktopRequest::Nothing));
    }

    #[test]
    fn the_panel_runs_first_and_each_head_keeps_its_order() {
        let tag = |n: u32| Work::HideOverlay(Id::new(n, 1));
        let mut queue = Queue::default();
        assert!(queue.is_empty());
        for n in 0..FRAME_SLOTS as u32 + 2 {
            assert_eq!(queue.push(Head::Desktop, tag(10 + n)), n == FRAME_SLOTS as u32, "a full head reports once and keeps the rest in order");
        }
        assert!(!queue.push(Head::Panel, tag(1)));
        assert!(!queue.push(Head::Panel, tag(2)));
        let mut order = Vec::new();
        while let Some(job) = queue.pop() {
            let Work::HideOverlay(id) = job else { panic!("only tags were queued") };
            order.push(id.index);
            if id.index == 11 {
                assert!(!queue.push(Head::Panel, tag(3)), "the panel overtakes a busy desktop");
            }
        }
        assert_eq!(order, [1, 2, 10, 11, 3, 12, 13, 14]);
        assert!(queue.is_empty());
    }

    #[test]
    fn viewer_input_queues_for_the_desktop_alone_and_wakes_it_once_per_report() {
        let remote = RemoteInput::new();
        let mut out = Vec::new();
        assert_eq!(remote.push(EV_ABS, ABS_X, 10), None, "no desktop: dropped");
        assert_eq!(remote.push(EV_SYN, SYN_REPORT, 0), None);
        assert!(!remote.pending());

        remote.attach(7);
        assert_eq!(remote.push(EV_ABS, ABS_X, 10), None);
        assert_eq!(remote.push(EV_ABS, ABS_Y, 20), None);
        assert!(remote.pending());
        assert_eq!(remote.push(EV_SYN, SYN_REPORT, 0), Some(7), "a report wakes the desktop");
        assert_eq!(remote.take(&mut out), Some((0, 0)));
        let parts: Vec<_> = out.drain(..).map(|r| r.parts()).collect();
        assert_eq!(parts, [(EV_ABS, ABS_X, 10), (EV_ABS, ABS_Y, 20), (EV_SYN, SYN_REPORT, 0)]);
        assert!(!remote.pending());

        assert_eq!(remote.push(EV_KEY, 30, 1), None);
        remote.detach(8);
        assert!(remote.pending(), "another session does not detach the desktop");
        remote.detach(7);
        assert!(!remote.pending(), "its queue goes with the desktop");
        assert_eq!(remote.push(EV_SYN, SYN_REPORT, 0), None);

        remote.attach(9);
        remote.push(EV_KEY, 30, 1);
        remote.attach(10);
        assert!(!remote.pending(), "a new desktop starts with an empty queue");
        assert_eq!(remote.push(EV_SYN, SYN_REPORT, 0), Some(10));
    }
}
