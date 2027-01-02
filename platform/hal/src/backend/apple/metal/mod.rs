//! The Metal backend of the HAL: `Backend` for macOS over the HAL tables. Resources come from
//! commands (`TextureCreate`, `BufferCreate`, `PipelineCreate` ... keyed by the ids Cx chose),
//! frames come as packets (`Frame`) and are encoded here and nowhere else, results go out as
//! events (`FrameDone` with GPU time, `Readback`, `PipelineReady`).
//!
//! A window is a `CAMetalLayer` of the AppKit shell (`super::appkit`): a window frame renders into
//! the layer's next drawable and presents it. With `open_flags::OFFSCREEN_WINDOWS` (a permanent
//! mode for GPU-real headless runs) a window is an offscreen render target of the window's size
//! and a finished frame is a presented frame. With `open_flags::RETAIN_WINDOWS` a real window
//! also keeps a copy of its newest frame, for snapshots.
//!
//! Moved from os/apple/metal.rs (see each module); the tables, ledger and command validation
//! are `backend::exec`'s.

mod compiles;
mod device;
mod frame;
mod layers;
mod media;
mod pipeline;
mod compute;
mod readback;
mod resources;
mod timing;
pub(crate) use timing::end_run;

use super::super::exec::{self, Gpu, OsCmd, PipeStatus};
use super::shell::Shared;
use super::media::Media;
use super::super::{Backend, WindowRead};
use crate::buffers::{CmdView, PipelineBlob};
use crate::cmds::PipelineLayout;
use crate::ledger::{Kind, LedgerEntry};
use crate::session::*;
use crate::table::SessionTable;
use crate::types::*;
use device::{Device, Done, Mailbox};
use timing::Failure;
pub use pipeline::compile_msl;
use makepad_apple_sys::*;
use resources::*;
use crate::FastMap;
use std::collections::HashSet;
use std::sync::{Arc, Mutex};

/// How long a transient render target may sit unbound before its GPU storage goes.
const TRANSIENT_IDLE_NS: u64 = 3_000_000_000;
/// The capture buffers are given back this long after the last frame that asked for one.
const CAPTURE_IDLE_NS: u64 = 2_000_000_000;
/// The device is asked how much it holds, and transient targets are looked at, this often.
const HOUSEKEEPING_NS: u64 = 250_000_000;
/// How long the compiled pipelines of a closed session wait for the next session to take them
/// (`pipeline::Compiled`), from the close or from the last one taken.
const KEPT_NS: u64 = 30_000_000_000;
/// A lost device is made again this long after a try that failed, the wait doubling up to the
/// second (`Metal::recover`).
const RESET_RETRY_NS: u64 = 250_000_000;
const RESET_RETRY_MAX_NS: u64 = 8_000_000_000;
/// How long a device reset waits for the old device's command buffers, so what they owe the
/// sessions comes before `DeviceReset`; what runs longer answers after it (`Metal::retired`).
const OLD_DEVICE_SETTLE: std::time::Duration = std::time::Duration::from_secs(2);
/// Retained instance data the HAL may drop is dropped, least recently used first, once the
/// device holds more than this fraction of its recommended working set, down to the low mark.
const RESIDENCY_HIGH: (u64, u64) = (3, 4);
const RESIDENCY_LOW: (u64, u64) = (5, 8);
/// The autorelease pool of a call into the backend: the thread that drives it has no run loop.
struct Pool(ObjcId);

impl Pool {
    fn new() -> Pool {
        Pool(unsafe { msg_send![class!(NSAutoreleasePool), new] })
    }
}

impl Drop for Pool {
    fn drop(&mut self) {
        unsafe {
            let _: () = msg_send![self.0, release];
        }
    }
}

/// A window realised as an offscreen target (the window itself, or the retained copy of a real
/// window's newest frame).
struct Win {
    gen: u32,
    tex: Tex,
    w: u32,
    h: u32,
}

pub struct Metal {
    leases: crate::lease::Pool<compute::LeaseBlock>,
    dev: Device,
    info: HalInfo,
    tex: SessionTable<Tex>,
    buf: SessionTable<Buf>,
    pipe: SessionTable<pipeline::Pipe>,
    compute: SessionTable<compute::Pipe>,
    win: SessionTable<Win>,
    /// App aliases resolve to host storage; lending never moves or frees that storage.
    window_aliases: FastMap<(u32, Id), Id>,
    overlays: FastMap<Id, frame::Overlay>,
    /// session 0's windows with a badge layer (by index), and the image each last presented:
    /// its retained image with the layer drawn over (what a snapshot of the window reads)
    badged: FastMap<u32, Option<Win>>,
    /// a badge layer frame is being encoded: its window pass draws into the drawable, over a
    /// copy of the window's retained image
    composing: bool,
    /// the window frame being encoded is read back (a snapshot, a capture): its drawable is
    /// copied out, so it must be one a blit can read (`window_target`)
    copied_out: bool,
    /// Dismissal retries when AppKit temporarily has no drawable.
    restores: FastMap<Id, Win>,
    /// Pick targets whose latest replay skipped a not-yet-ready draw.
    pick_pending: std::collections::HashSet<(u32, Id)>,
    /// Texture generations named as attachments by ordinary draw passes.
    pass_targets: HashSet<(u32, Id)>,
    batch: Option<frame::Batch>,
    /// Owners of command buffers committed while encoding, credited when the world is available.
    committed: Vec<Option<u32>>,
    frame_scratch: frame::FrameScratch,
    ticket_pool: Arc<frame::TicketPool>,
    name_interner: HashSet<Arc<str>>,
    pass_name_pool: timing::PassNamePool,
    uploads: Vec<Upload>,
    housekept_ns: u64,
    /// the window system, `None` in offscreen mode
    shell: Option<&'static Shared>,
    /// real windows keep a copy of their newest frame
    retain: bool,
    /// the drawable the window frame being encoded renders into
    frame_drawable: Option<frame::FrameDrawable>,
    /// the one taken for the batch about to come; what the batch leaves goes back to its layer
    drawable_ahead: Arc<Mutex<Option<frame::DrawableAhead>>>,
    native_windows: layers::Windows,
    native_sync: bool,
    /// the size the ledger last saw of each real window's drawables
    layer_sizes: FastMap<(u32, u32), LayerSize>,
    /// video playback, audio, camera ...: everything of os/apple that is not Metal or AppKit
    media: Media,
    /// the pool of capture buffers a recorder's frames are copied into, and when it was last used
    capture: Option<super::media::capture::Pool>,
    capture_ns: u64,
    /// `frame::depth_only`'s and `frame::pass_samples`' scratch: the (pipeline, blend) pairs of a
    /// pass already asked
    depth_only_seen: Vec<(u32, bool)>,
    /// Distinct pipeline generations and blend modes in the pass being planned before submit.
    work_ahead_seen: Vec<(Id, bool)>,
    /// an MSAA pass into a window layer's segment drew single sampled, and said so
    segment_msaa_said: bool,
    /// an MSAA pass made a twin of an attachment (`frame::twins`): passes drawn single sampled
    /// mark what they draw into as not held by its twin
    twinned: bool,
    /// the GPU profiler's encoders of the frame being encoded (moved into its ticket)
    prof: Vec<frame::ProfPass>,
    /// the profiled frame being encoded
    prof_key: Option<crate::gpu_prof::FrameKey>,
    /// Draws left out so far for a pipeline variant still compiling (a frame that adds to it is
    /// partial, `FramePartial`).
    pending_draws: u64,
    /// The sessions heard `DeviceLost` and the device is not made again yet (`recover`).
    lost_posted: bool,
    /// a device loss to simulate (`simulate_device_loss`; `MAKEPAD_HAL_SIMULATE_DEVICE_LOSS_MS`
    /// after the backend was made)
    simulate: bool,
    simulate_at_ns: Option<u64>,
    /// the system said the GPU went away (`removal`)
    removed: Arc<std::sync::atomic::AtomicBool>,
    /// the device the removal observer watches for (its pointer), and the observer
    watched: Arc<std::sync::atomic::AtomicUsize>,
    #[cfg(target_os = "macos")]
    _observer: Option<RemovalObserver>,
    /// when a reset that failed is tried again, and how many tries failed since the loss
    retry_ns: u64,
    reset_failures: u32,
    /// the mailboxes of replaced devices: what their command buffers still answer the sessions,
    /// until nothing can push there
    retired: Vec<Mailbox>,
    /// the compiled pipelines of the app session that closed last, for the next one to take
    /// (`pipeline::Compiled`), and when that session closed or the next took one
    kept: Vec<pipeline::Compiled>,
    kept_ns: u64,
}

fn device_uniform_align(device: ObjcId) -> u32 {
    const MTL_GPU_FAMILY_APPLE1: i64 = 1001;
    let apple_gpu: bool = unsafe {
        if msg_send![device, respondsToSelector: sel!(supportsFamily:)] {
            msg_send![device, supportsFamily: MTL_GPU_FAMILY_APPLE1]
        } else { false }
    };
    if apple_gpu { 16 } else { 256 }
}

impl Metal {
    /// `None` when there is no Metal device, or when real windows are wanted and the host never
    /// ran the main loop. `sessions` makes a GPU result's session look, `notify` every pump (the
    /// shell's events).
    pub fn new(flags: u32, sessions: crate::doorbell::SessionBells, notify: crate::doorbell::Doorbell) -> Option<Metal> {
        let dev = Device::new(Mailbox::new(sessions))?;
        let shell = if flags & open_flags::OFFSCREEN_WINDOWS == 0 {
            let shell = Shared::global();
            if !shell.start(dev.device, flags, notify) {
                eprintln!("[metal] the window system did not start: the host must run makepad_hal::run_main_loop on the main thread");
                return None;
            }
            Some(shell)
        } else {
            None
        };
        let texture_compression = unsafe {
            let bc: bool = if msg_send![dev.device, respondsToSelector: sel!(supportsBCTextureCompression)] { msg_send![dev.device, supportsBCTextureCompression] } else { false };
            // MTLGPUFamilyApple2 (1002): every Apple GPU samples ASTC LDR
            let astc: bool = if msg_send![dev.device, respondsToSelector: sel!(supportsFamily:)] { msg_send![dev.device, supportsFamily: 1002i64] } else { false };
            (bc, astc)
        };
        // the sample counts an MSAA pass may ask for (`Pass::samples`), as the GPU has them
        let msaa = [2u32, 4, 8].into_iter().fold(1, |m, n| {
            let has: bool = unsafe { msg_send![dev.device, supportsTextureSampleCount: n as u64] };
            if has { m | n } else { m }
        });
        let mut formats = format::all().fold(0u64, |bits, f| bits | 1 << f);
        if !texture_compression.0 {
            formats &= !(1 << format::BC7 | 1 << format::BC5);
        }
        if !texture_compression.1 {
            formats &= !(1 << format::ASTC4X4);
        }
        let threads: MTLSize = unsafe { msg_send![dev.device, maxThreadsPerThreadgroup] };
        let info = HalInfo {
            uniform_align: device_uniform_align(dev.device), max_uniform_block: 65_536,
            session: 0,
            backend: backend_id::METAL,
            dialect: dialect::MSL,
            flags: info_flags::STENCIL_PLANE_UPLOAD | info_flags::WINDOW_LAYERS | info_flags::COMPUTE | info_flags::DRAW_STORAGE_BUFFERS | info_flags::FRAGMENT_STORAGE_WRITES | info_flags::DEPTH_CLAMP | info_flags::DEVICE_RESET | info_flags::SHADER_CONST_TABLE
                | if shell.is_some() { info_flags::DISPLAY_CLOCK } else { 0 }
                | if shell.is_some() && cfg!(target_os = "macos") { info_flags::WINDOW_BADGES } else { 0 },
            formats,
            msaa,
            dpi: shell.map_or(1.0, |s| s.dpi()),
            max_texture: 16384,
            // The supported Apple and Mac Metal GPU families share this 3D texture limit.
            max_volume_dimension: 2048,
            volume_formats: formats & !((1 << format::DEPTH32F) | (1 << format::DEPTH24_STENCIL8)
                | (1 << format::DEPTH16) | (1 << format::DEPTH32F_STENCIL8) | (1 << format::NV12)
                | (1 << format::BC7) | (1 << format::BC5) | (1 << format::ASTC4X4)),
            max_window: [16384, 16384],
            // the client's two: a third drawable would add a frame of latency
            max_frames_in_flight: 0,
            max_buffer: crate::gpu_limits::max_gpu_buffer_bytes(),
            working_set: crate::gpu_limits::gpu_working_set_bytes(),
            vendor_id: 0x106b,
            // Apple silicon shares memory with the CPU; a Mac with a discrete
            // card reports its own name and no unified memory.
            device_kind: if dev.unified_memory { device_kind::INTEGRATED } else { device_kind::DISCRETE },
            device_name: Default::default(),
            storage_formats: (1 << format::R16F) | (1 << format::R8) | (1 << format::R32F) | (1 << format::R32UINT) | (1 << format::RGBA8) | (1 << format::RGBA16F),
            max_workgroup_size: [threads.width as u32, threads.height as u32, threads.depth as u32],
            max_workgroup_invocations: threads.width as u32,
        };
        let mut info = info;
        info.set_device_name(&dev.name);
        let removed: Arc<std::sync::atomic::AtomicBool> = Default::default();
        let watched = Arc::new(std::sync::atomic::AtomicUsize::new(dev.device as usize));
        #[cfg(target_os = "macos")]
        let _observer = RemovalObserver::new(watched.clone(), removed.clone(), dev.mailbox.fresh());
        Some(Metal {
            dev,
            info,
            tex: SessionTable::default(),
            leases: Default::default(),
            buf: SessionTable::default(),
            pipe: SessionTable::default(),
            compute: SessionTable::default(),
            win: SessionTable::default(),
            window_aliases: FastMap::default(),
            overlays: FastMap::default(),
            badged: FastMap::default(),
            composing: false,
            copied_out: false,
            restores: FastMap::default(),
            pick_pending: Default::default(),
            pass_targets: Default::default(),
            batch: None,
            committed: Vec::new(),
            frame_scratch: Default::default(),
            ticket_pool: Default::default(),
            name_interner: Default::default(),
            pass_name_pool: Default::default(),
            uploads: Vec::new(),
            housekept_ns: 0,
            shell,
            retain: flags & open_flags::RETAIN_WINDOWS != 0,
            frame_drawable: None,
            drawable_ahead: Default::default(),
            native_windows: layers::Windows::default(),
            native_sync: false,
            layer_sizes: FastMap::default(),
            media: Media::new(),
            capture: None,
            capture_ns: 0,
            depth_only_seen: Vec::new(),
            work_ahead_seen: Vec::new(),
            segment_msaa_said: false,
            twinned: false,
            prof: Vec::new(),
            prof_key: None,
            pending_draws: 0,
            lost_posted: false,
            simulate: false,
            simulate_at_ns: crate::backend::simulated_loss_at(),
            removed,
            watched,
            #[cfg(target_os = "macos")]
            _observer,
            retry_ns: 0,
            reset_failures: 0,
            retired: Vec::new(),
            kept: Vec::new(),
            kept_ns: 0,
        })
    }

    fn window_key(&self, sid: u32, window: Id) -> (u32, Id) {
        self.window_aliases.get(&(sid, window)).map_or((sid, window), |host| (HOST, *host))
    }

    fn retained_window(&self, owner: u32, id: Id) -> Option<&Win> {
        // a window with a badge layer reads as it was last presented: with the layer
        if let Some(Some(composed)) = self.badged.get(&id.index).filter(|_| owner == HOST) {
            if composed.gen == id.gen { return Some(composed); }
        }
        self.win.get(owner, id.index).filter(|w| w.gen == id.gen).or_else(|| {
            if owner != HOST { return None; }
            self.overlays.get(&id).and_then(|o| o.base.as_ref()).or_else(|| self.restores.get(&id))
        })
    }

    fn label(s: &Session, attr: Attr) -> &str {
        s.string(attr.label).or_else(|| s.string(attr.owner)).or_else(|| s.string(attr.site)).unwrap_or("hal")
    }

    fn attr_of(s: &Session, kind: Kind, id: Id) -> Attr {
        s.ledger.get(kind, id.index).filter(|e| e.gen == id.gen).map(|e| e.attr).unwrap_or_default()
    }

    /// The first outcome of a pipeline's compile ends its pending count.
    fn announce(pipes: &mut SessionTable<pipeline::Pipe>, s: &mut Session, id: Id) {
        if let Some(p) = pipes.get_mut(s.id, id.index).filter(|p| p.gen == id.gen) {
            if !std::mem::replace(&mut p.announced, true) {
                s.pipelines_pending = s.pipelines_pending.saturating_sub(1);
            }
        }
    }

    /// Applies what finished on the GPU to the sessions: events, counters.
    fn drain(&mut self, world: &mut World) {
        let completions = self.dev.mailbox.take();
        // Announce loss before any completion in the same drain can retire its
        // dispatch metadata or publish bytes from a later command buffer. Only a failure that
        // took the device is a loss (`timing::Failure`); one that failed its own work is not.
        if !self.lost_posted && completions.iter().any(|done| matches!(done, Done::Frame { failure: Some(Failure::Device), .. } | Done::BufferLeases { status: crate::readback::DEVICE_LOST, .. })) {
            exec::device_lost(world);
            self.lost_posted = true;
        }
        // What replaced devices still answer: their frames and reads, owed and delivered; never
        // a loss (it was replaced) nor a pipeline (rebuilt on this device, it answers again).
        let mut owed = Vec::new();
        self.retired.retain(|mailbox| {
            let alone = mailbox.alone();
            owed.extend(mailbox.take().into_iter().filter(|done| !matches!(done, Done::PipelineReady { .. } | Done::PipelineLayoutReady { .. } | Done::PipelineLayoutFailed { .. } | Done::PipelineFailed { .. })));
            !alone
        });
        for done in owed.into_iter().chain(completions) {
            let (sid, incarnation) = match &done {
                Done::Frame { sid, incarnation, .. } | Done::DispatchTime { sid, incarnation, .. } | Done::Readback { sid, incarnation, .. } | Done::BufferLeases { sid, incarnation, .. }
                | Done::PipelineReady { sid, incarnation, .. } | Done::PipelineLayoutReady { sid, incarnation, .. }
                | Done::PipelineLayoutFailed { sid, incarnation, .. }
                | Done::PipelineFailed { sid, incarnation, .. } | Done::Surface { sid, incarnation, .. } => (*sid, incarnation),
            };
            // Every completion belongs to a session incarnation, including driver callbacks
            // which can finish long after the session id has been reused by a relaunch.
            if !world.session(sid).is_some_and(|s| Arc::ptr_eq(&s.font_frames, incarnation)) {
                if let Done::Surface { buffer, .. } = done { unsafe { CFRelease(buffer as *const std::ffi::c_void) }; }
                continue;
            }
            match done {
                Done::DispatchTime { sid, name, gpu_ns, .. } => world.to_session(sid, |q| q.dispatch_time(name.as_bytes(), gpu_ns)),
                Done::Frame { sid, target, frame, gpu_ns, present_ns, gpu_span, failure, partial, window, kind, .. } => {
                    let ran = failure.is_none();
                    if window && ran && kind & target::OVERLAY == 0 {
                        world.window_presented(sid, target, frame, gpu_ns, present_ns);
                        if let Some(shell) = self.shell {
                            shell.presented();
                        }
                    }
                    if let Some(s) = world.session_mut(sid) {
                        if failure == Some(Failure::Work) {
                            s.stats.failed_frames += 1;
                            // what it drew (and the retained copies) never landed: the app draws
                            // again, in full (this backend draws no damage rects)
                            s.events.redraw(target, false);
                        }
                        s.stats.frames += 1;
                        if gpu_ns > 0 {
                            s.stats.gpu_frames += 1;
                            s.stats.gpu_ns_total += gpu_ns;
                            s.stats.gpu_ns_max = s.stats.gpu_ns_max.max(gpu_ns);
                        }
                    }
                    // the one place FrameDone is posted: the presenter, and the parent of a lent
                    // window. A frame whose buffer failed its own work is finished all the same,
                    // never presented, and its app paints again; one of a lost device is not
                    // (the sessions heard DeviceLost).
                    if failure != Some(Failure::Device) {
                        if partial && ran { world.frame_partial(sid, target, frame); }
                        world.frame_done(sid, target, kind, frame, gpu_ns, present_ns, gpu_span);
                    }
                }
                Done::Surface { sid, window, w, h, buffer, .. } => match world.session_mut(sid) {
                    Some(s) => s.events.screen_surface(window, [w as u16, h as u16], buffer as u64),
                    // the session is gone: nobody takes the buffer
                    None => unsafe { CFRelease(buffer as *const std::ffi::c_void) },
                },
                Done::BufferLeases { sid, req, status, leases, .. } => world.to_session(sid, |q| q.buffer_leases(req, status, leases)),
                Done::Readback { sid, req, status, rect, lease, .. } => {
                    if let Some(s) = world.session_mut(sid) {
                        s.events.readback(req, status, rect, lease);
                    }
                }
                Done::PipelineReady { sid, id, .. } => {
                    if let Some(s) = world.session_mut(sid) {
                        if s.pipelines.get(sid, id).is_ok() {
                            Self::announce(&mut self.pipe, s, id);
                            if let Some(p) = self.compute.get_mut(sid, id.index).filter(|p| p.gen == id.gen) {
                                if !std::mem::replace(&mut p.announced, true) { s.pipelines_pending = s.pipelines_pending.saturating_sub(1); }
                            }
                            s.events.pipeline_ready(id);
                        }
                    }
                }
                Done::PipelineLayoutReady { sid, id, layout, .. } => {
                    if let Some(s) = world.session_mut(sid) {
                        if s.pipelines.get(sid, id).is_ok() {
                            s.events.pipeline_layout_ready(id, layout);
                        }
                    }
                }
                Done::PipelineLayoutFailed { sid, id, layout, log, .. } => {
                    if let Some(s) = world.session_mut(sid) {
                        if s.pipelines.get(sid, id).is_ok() {
                            s.events.pipeline_layout_failed(id, layout, log.as_bytes());
                        }
                    }
                }
                Done::PipelineFailed { sid, id, log, .. } => {
                    if let Some(s) = world.session_mut(sid) {
                        if s.pipelines.get(sid, id).is_ok() {
                            Self::announce(&mut self.pipe, s, id);
                            if let Some(p) = self.compute.get_mut(sid, id.index).filter(|p| p.gen == id.gen) {
                                if !std::mem::replace(&mut p.announced, true) { s.pipelines_pending = s.pipelines_pending.saturating_sub(1); }
                            }
                            s.events.pipeline_failed(id, log.as_bytes());
                        }
                    }
                }
            }
        }
    }

    /// The device-wide upkeep: what the device holds against the ledger, transient targets given
    /// back, retained instance data dropped under pressure.
    fn housekeeping(&mut self, world: &mut World) {
        let now = world.now();
        if now.saturating_sub(self.housekept_ns) < HOUSEKEEPING_NS {
            return;
        }
        self.housekept_ns = now;
        self.native_windows.expire();
        // recording is over (no frame asked for a capture for a while): the buffers go back
        if self.capture.is_some() && now.saturating_sub(self.capture_ns) > CAPTURE_IDLE_NS {
            self.capture = None;
        }
        // what the backend keeps and nothing uses goes; what it holds goes on the host's ledger
        let clock = crate::clock_ns();
        self.dev.arena_trim(clock);
        self.leases.trim(clock);
        if let Some(Some(pass_clock)) = &self.dev.clock { pass_clock.trim(clock); }
        // what the session before left and the running one did not take for a while
        if !self.kept.is_empty() && clock.saturating_sub(self.kept_ns) > KEPT_NS {
            self.kept = Vec::new();
        }
        self.dev.pools.set_count(crate::ledger::Pool::KeptPipelines, self.kept.len() as u64);
        // the queue keeps driver memory for the most command buffers it had at once
        self.dev.pools.set_count(crate::ledger::Pool::CommandBuffers, self.dev.peak_in_flight);
        if let Some(host) = world.session_mut(HOST) {
            let frame = host.frame;
            host.ledger.set_pools(&self.dev.pools, frame, now);
        }
        let allocated = self.dev.device_allocated();
        let os_graphics = device::graphics_footprint();
        let completed = self.dev.completed.load(std::sync::atomic::Ordering::Acquire);
        for sid in world.session_ids() {
            let Some(s) = world.session_mut(sid) else { continue };
            s.ledger.device_allocated = Some(allocated);
            s.ledger.os_graphics = os_graphics;
            // transient render targets idle for a while give their storage back; the app is told
            // and produces them again when they are next needed
            let idle: Vec<Id> = s
                .textures
                .keys_of(sid)
                .into_iter()
                .filter(|id| {
                    let transient = s.textures.get(sid, *id).is_ok_and(|e| e.val.usage & usage::TRANSIENT != 0);
                    let last = s.ledger.get(Kind::Texture, id.index).map_or(now, |l| l.last_used_ns.max(l.created_ns));
                    transient && now.saturating_sub(last) >= TRANSIENT_IDLE_NS && self.tex.get(sid, id.index).is_some_and(|t| t.gen == id.gen && t.last_bound <= completed)
                })
                .collect();
            for id in idle {
                if let Some(t) = self.tex.remove(sid, id.index) {
                    self.dev.retire(Box::new(t));
                    if let Some(l) = s.ledger.get_mut(Kind::Texture, id.index) {
                        l.bytes = 0;
                    }
                    s.events.texture_evicted(id);
                }
            }
        }
        // pressure: least recently used evictable buffers no pending command buffer reads
        let high = self.dev.recommended_working_set / RESIDENCY_HIGH.1 * RESIDENCY_HIGH.0;
        if allocated > high {
            let low = self.dev.recommended_working_set / RESIDENCY_LOW.1 * RESIDENCY_LOW.0;
            let mut victims: Vec<(u64, u32, Id, u64)> = Vec::new();
            for sid in world.session_ids() {
                let Some(s) = world.session(sid) else { continue };
                for id in s.buffers.keys_of(sid) {
                    let Some(b) = self.buf.get(sid, id.index).filter(|b| b.gen == id.gen && b.evictable && b.last_bound <= completed) else { continue };
                    let last = s.ledger.get(Kind::Buffer, id.index).map_or(0, |l| l.last_used_ns.max(l.created_ns));
                    victims.push((last, sid, id, b.allocated()));
                }
            }
            victims.sort_by_key(|v| v.0);
            let mut held = allocated;
            for (_, sid, id, bytes) in victims {
                if held <= low {
                    break;
                }
                if let Some(b) = self.buf.remove(sid, id.index) {
                    self.dev.retire(Box::new(b));
                }
                if let Some(s) = world.session_mut(sid) {
                    let _ = s.buffers.remove(sid, id);
                    s.ledger.remove(Kind::Buffer, id.index);
                    s.events.buffer_evicted(id);
                }
                held = held.saturating_sub(bytes);
            }
        }
    }
}

// SAFETY: the Hal drives the backend under its state lock, one thread at a time; the Metal
// objects it holds are usable from any thread
unsafe impl Send for Metal {}

impl Backend for Metal {
    /// Answered once the command buffers made so far ran (an IOSurface reader on another queue
    /// or device reads after it).
    fn frame_completion(&mut self, _session: u32, reply: crate::completion::CompletionReply) {
        let _pool = Pool::new();
        // the newest buffer may be one a pump left open: nobody else has to submit it
        self.end_batch();
        self.dev.when_completed(reply);
    }
    fn info(&self) -> HalInfo {
        self.info
    }

    /// The process ends next: what was encoded is committed and the threads that call Metal
    /// (submit, allocator) are joined. The hang watchdog only reads the in-flight list.
    fn before_exit(&mut self) {
        let _pool = Pool::new();
        self.end_batch();
        self.dev.stop_workers();
    }

    fn submit(&mut self, world: &mut World, sid: u32, view: &CmdView) {
        let _pool = Pool::new();
        exec::submit(self, world, sid, view);
        drop(crate::lock(&self.drawable_ahead).take());
        self.account_host_layers(world);
        self.end_session_batch(world, sid);
    }

    fn work_ahead(&mut self, world: &World, sid: u32, view: &CmdView) -> Option<Box<dyn FnOnce() + Send>> {
        self.plan_work_ahead(world, sid, view)
    }

    fn host_gpu(&mut self) -> Option<&mut dyn Gpu> {
        Some(self)
    }

    fn simulate_device_loss(&mut self) {
        self.simulate = true;
    }

    fn step(&mut self, world: &mut World, sid: u32) {
        let _pool = Pool::new();
        if let Some(shell) = self.shell {
            shell.drain_events(sid, world);
            // gone to the background: the arena's free chunks past the first two go now, not once idle
            if shell.backgrounded.swap(false, std::sync::atomic::Ordering::AcqRel) {
                self.dev.arena_trim(u64::MAX);
            }
        }
        self.dev.flush_submissions();
        self.drain(world);
        self.recover(world);
        self.housekeeping(world);
        let now = world.now();
        if sid == HOST && !self.restores.is_empty() {
            if let Some(s) = world.session_mut(HOST) { self.restore_overlays(s, now); }
            self.account_host_layers(world);
            self.end_session_batch(world, HOST);
        }
        if let Some(s) = world.session_mut(sid) {
            self.media.step(&mut media::MetalSink { dev: &self.dev, tex: &mut self.tex, now }, s);
        }
        exec::step_timers(world, sid);
    }

    fn deliver(&mut self, world: &mut World) {
        let _pool = Pool::new();
        self.drain(world);
    }

    fn next_due(&self, world: &World, sid: u32) -> Option<u64> {
        // timers, and the next look at transient targets while some hold storage
        let timer = exec::next_timer(world, sid).into_iter().chain(self.media.next_due(sid, world.now())).min();
        let trim = world.session(sid).and_then(|s| {
            s.textures
                .iter_of(sid)
                .filter(|(id, e)| e.val.usage & usage::TRANSIENT != 0 && self.tex.contains(sid, id.index))
                .filter_map(|(id, _)| {
                    s.ledger.get(Kind::Texture, id.index)
                        .map(|l| l.last_used_ns.max(l.created_ns) + TRANSIENT_IDLE_NS)
                })
                .min()
        });
        let restore = (sid == HOST && !self.restores.is_empty()).then(|| world.now() + 16_666_667);
        // the arena's next spare chunk going idle, which `housekeeping` gives back even if nothing else wakes the pump
        let arena = self.dev.arena_trim_due(self.housekept_ns).map(|due| due.max(self.housekept_ns + HOUSEKEEPING_NS));
        // a lost device is tried again (`recover`) without anything else to wake the HAL, and a
        // simulated loss comes at its time
        let reset = self.lost_posted.then(|| self.retry_ns.max(world.now() + 1_000_000));
        timer.into_iter().chain(trim).chain(restore).chain(arena).chain(reset).chain(self.simulate_at_ns).chain(self.native_windows.next_due(sid, world.now())).min()
    }

    fn session_closed(&mut self, world: &mut World, sid: u32) {
        self.native_windows.close(sid, None);
        // commands this session left pending belong to its objects: they go out first
        self.end_session_batch(world, sid);
        let lent: Vec<_> = self.window_aliases.iter().filter(|((s, _), _)| *s == sid).map(|((_, id), host)| (*id, *host)).collect();
        let now = world.now();
        for (id, host) in lent {
            if let Some(s) = world.session_mut(HOST) { self.set_overlay(s, host, None, Id::NONE, now); }
            self.window_lent(sid, id, host, false);
        }
        if sid == HOST {
            let ids: Vec<_> = self.overlays.keys().chain(self.restores.keys()).copied().collect();
            for id in ids { self.drop_overlay(id); }
        }
        self.end_session_batch(world, HOST);
        world.entry_changes.extend(self.media.session_closed(sid));
        for (_, t) in self.tex.take_session(sid) {
            self.dev.retire(Box::new(t));
        }
        for (_, b) in self.buf.take_session(sid) {
            self.dev.retire(Box::new(b));
        }
        // an app session's compiled pipelines wait for the next session (a restart in place makes
        // the same ones again); what the session before left and this one did not take goes
        let pipes = self.pipe.take_session(sid);
        if sid != HOST && !world.session(sid).is_some_and(|s| s.auxiliary) {
            self.kept = pipes.iter().filter_map(|(_, p)| p.state.compiled(&p.desc)).collect();
            self.kept_ns = crate::clock_ns();
        }
        drop(pipes);
        self.compute.take_session(sid);
        for (_, w) in self.win.take_session(sid) {
            self.dev.retire(Box::new(w.tex));
        }
        self.pick_pending.retain(|(session, _)| *session != sid);
        self.pass_targets.retain(|(session, _)| *session != sid);
        self.layer_sizes.retain(|k, _| k.0 != sid);
        if let Some(shell) = self.shell {
            shell.session_closed(sid);
        }
        exec::free_session(world, sid);
    }

    fn begin_window_read(&mut self, world: &mut World, sid: u32, window: Option<Id>) -> Option<WindowRead> {
        let _pool = Pool::new();
        let id = window.or_else(|| world.session(sid)?.windows.keys_of(sid).into_iter().next())?;
        let (sid, id) = self.window_key(sid, id);
        self.read_window(world, sid, id)
    }
}

impl Gpu for Metal {
    #[cfg(target_os = "macos")]
    fn a11y_notify(&mut self, window: u64, notifications: &[makepad_a11y::Notification]) {
        super::appkit::a11y::notify(window, notifications);
    }

    #[cfg(any(target_os = "ios", target_os = "tvos"))]
    fn a11y_notify(&mut self, window: u64, notifications: &[makepad_a11y::Notification]) {
        super::uikit::a11y::notify(window, notifications);
    }

    fn gpu_budget(&self) -> Option<(u64, u64)> {
        Some((self.info.working_set, self.dev.device_allocated()))
    }
    fn texture_create(&mut self, s: &mut Session, id: Id, t: &mut TextureObj) -> Result<(), String> {
        let label = Self::label(s, Self::attr_of(s, Kind::Texture, id));
        let tex = create_texture(self.dev.device, t, id.gen, label)?;
        t.bytes = allocated_size(tex.obj.as_id());
        if let Some(old) = self.tex.insert(s.id, id.index, tex) {
            self.dev.retire(Box::new(old));
        }
        Ok(())
    }

    fn texture_update(&mut self, s: &mut Session, id: Id, t: &TextureObj, mip: u16, rect: [u32; 4], layer: u32, data: &[u8]) {
        let Some(tex) = self.tex.get(s.id, id.index).filter(|x| x.gen == id.gen) else { return };
        let texture = tex.obj.clone();
        let [x, y, w, h] = rect;
        let (row, rows) = row_layout(t.format, w, h);
        let (_, seq) = self.ensure_batch();
        self.batch.as_mut().unwrap().owner.get_or_insert(s.id);
        // a depth-stencil texture takes its depth (f32, as Metal keeps it) and its stencil apart
        let planes = match format::split_depth_stencil(t.format, data) {
            Some((mut depth, stencil)) => {
                if t.format == format::DEPTH24_STENCIL8 {
                    for d in depth.chunks_exact_mut(4) {
                        let unorm = u32::from_le_bytes([d[0], d[1], d[2], d[3]]);
                        d.copy_from_slice(&(unorm as f32 / 16_777_215.0).to_le_bytes());
                    }
                }
                vec![(std::borrow::Cow::Owned(depth), w as u64 * 4, BLIT_DEPTH_FROM_DEPTH_STENCIL), (std::borrow::Cow::Owned(stencil), w as u64, BLIT_STENCIL_FROM_DEPTH_STENCIL)]
            }
            None => vec![(std::borrow::Cow::Borrowed(data), row, 0)],
        };
        for (bytes, bytes_per_row, option) in planes {
            // uploads come from host buffers freed right after the call (the font service's atlas
            // rectangles): same address and length is not same content
            let Some(loc) = self.dev.arena_put_transient(&bytes, seq) else {
                s.stats.skipped_draws += 1;
                return;
            };
            let (origin, dst_layer) = if t.is_volume() {
                ([x as u64, y as u64, layer as u64], 0)
            } else {
                ([x as u64, y as u64, 0], layer as u64)
            };
            self.uploads.push(Upload { texture: texture.clone(), staging: loc.buffer, offset: loc.offset, bytes_per_row, rows, size: [w as u64, h as u64, 1], mip: mip as u64, layer: dst_layer, origin, option });
        }
    }

    fn texture_update_stencil(&mut self, s: &mut Session, id: Id, mip: u16, rect: [u32; 4], layer: u32, data: &[u8]) {
        let Some(tex) = self.tex.get(s.id, id.index).filter(|t| t.gen == id.gen) else { return };
        let texture = tex.obj.clone();
        let (_, seq) = self.ensure_batch();
        self.batch.as_mut().unwrap().owner.get_or_insert(s.id);
        let Some(loc) = self.dev.arena_put_transient(data, seq) else { s.stats.skipped_draws += 1; return };
        let [x, y, w, h] = rect.map(u64::from);
        self.uploads.push(Upload { texture, staging: loc.buffer, offset: loc.offset, bytes_per_row: w,
            rows: h, size: [w, h, 1], mip: u64::from(mip), layer: u64::from(layer),
            origin: [x, y, 0], option: BLIT_STENCIL_FROM_DEPTH_STENCIL });
    }

    fn volume_limit(&self, fmt: u32) -> u32 {
        if fmt < 64 && self.info.volume_formats & (1u64 << fmt) != 0 { self.info.max_volume_dimension } else { 0 }
    }

    fn texture_update_3d(&mut self, s: &mut Session, id: Id, t: &TextureObj,
        origin: [u32; 3], extent: [u32; 3], data: &[u8]) -> Result<(), String> {
        let tex = self.tex.get(s.id, id.index).filter(|tex| tex.gen == id.gen).ok_or("missing Metal volume")?;
        let texture = tex.obj.clone();
        let (_, seq) = self.ensure_batch();
        self.batch.as_mut().unwrap().owner.get_or_insert(s.id);
        let loc = self.dev.arena_put_volume(data, seq).ok_or("Metal staging allocation failed")?;
        let (bytes_per_row, rows) = row_layout(t.format, extent[0], extent[1]);
        self.uploads.push(Upload { texture, staging: loc.buffer, offset: loc.offset, bytes_per_row, rows,
            size: extent.map(u64::from), mip: 0, layer: 0, origin: origin.map(u64::from), option: 0 });
        Ok(())
    }

    fn texture_destroy(&mut self, sid: u32, id: Id) {
        self.pick_pending.remove(&(sid, id));
        self.pass_targets.remove(&(sid, id));
        if self.tex.get(sid, id.index).is_some_and(|t| t.gen <= id.gen) {
            if let Some(t) = self.tex.remove(sid, id.index) {
                self.dev.retire(Box::new(t));
            }
        }
    }

    fn texture_readback(&mut self, s: &mut Session, id: Id, req: u32, rect: [u32; 4]) {
        self.readback_texture(s, id, req, rect);
    }

    fn capture_texture(&mut self, s: &mut Session, id: Id, done: Box<dyn FnOnce(Option<Vec<u8>>) + Send>) {
        self.capture_texture_storage(s, id, done);
    }

    fn capture_buffer(&mut self, sid: u32, id: Id) -> Option<Vec<u8>> {
        let b = self.buf.get(sid, id.index).filter(|b| b.gen == id.gen)?;
        // SAFETY: a shared buffer of at least `size` bytes; writes happen on this thread only
        Some(unsafe { std::slice::from_raw_parts(b.contents, b.size as usize) }.to_vec())
    }

    fn texture_share(&mut self, s: &mut Session, id: Id) {
        let handle = self.tex.get(s.id, id.index).filter(|t| t.gen == id.gen).map_or(0, |t| t.surface_id as u64);
        s.events.texture_shared(id, handle);
    }

    fn texture_import(&mut self, s: &mut Session, id: Id, handle: u64, kind: u32) -> Option<TextureObj> {
        let (tex, w, h, fmt) = import_surface(self.dev.device, IOSurfaceID::try_from(handle).ok()?, id.gen, kind)?;
        if let Some(old) = self.tex.insert(s.id, id.index, tex) {
            self.dev.retire(Box::new(old));
        }
        let usage = if kind == texture_handle::NATIVE { usage::SAMPLED | usage::RENDER_TARGET } else { usage::SAMPLED };
        Some(TextureObj { format: fmt, w, h, depth: 1, mips: 1, usage, bytes: 0, imported: true, uploaded: 0, lent: None })
    }

    fn buffer_create(&mut self, s: &mut Session, id: Id, b: &mut BufferObj) -> Result<(), String> {
        let buf = Buf::new(self.dev.device, id.gen, b.size).ok_or_else(|| format!("a {} byte buffer could not be allocated", b.size))?;
        b.bytes = buf.allocated();
        if let Some(old) = self.buf.insert(s.id, id.index, buf) {
            self.dev.retire(Box::new(old));
        }
        Ok(())
    }

    fn buffer_update_parts(&mut self, s: &mut Session, id: Id, b: &mut BufferObj, parts: BufferParts<'_>) {
        let append = b.kind & buffer_kind::APPEND != 0;
        // SAFETY (both iterators): called inside the hal_submit call that lent the parts.
        let blit_batch = if !append && b.kind & buffer_kind::KIND_MASK == buffer_kind::STORAGE {
            if !unsafe { parts.iter() }.any(|(_, data)| !data.is_empty()) { return; }
            let batch = self.ensure_batch();
            self.flush_uploads();
            Some(batch)
        } else { None };
        let Some(buf) = self.buf.get_mut(s.id, id.index).filter(|b| b.gen == id.gen) else { s.bad(); return; };
        for (off, data) in unsafe { parts.iter() } {
            let size = buf.size;
            if !append && off.checked_add(data.len() as u64).is_none_or(|end| end > size) {
                eprintln!("[hal-metal] buffer {id:?} upload offset={off} bytes={} exceeds buffer size={size}", data.len());
                s.bad(); continue;
            }
            if let Some((cb, seq)) = blit_batch {
                // Storage may contain GPU writes: never copy its contents on the CPU.
                // A queued blit preserves untouched bytes and orders the update with dispatches.
                if data.is_empty() { continue; }
                let staging: ObjcId = unsafe { msg_send![self.dev.device, newBufferWithBytes: data.as_ptr() as *const std::ffi::c_void length: data.len() as u64 options: MTLResourceOptions::StorageModeShared] };
                let Some(staging) = NonNull::new(staging).map(RcObjcId::from_owned) else { s.bad(); continue; };
                unsafe {
                    let encoder: ObjcId = msg_send![cb, blitCommandEncoder];
                    let _: () = msg_send![encoder, copyFromBuffer: staging.as_id() sourceOffset: 0u64 toBuffer: buf.buffer.as_id() destinationOffset: off size: data.len() as u64];
                    let _: () = msg_send![encoder, endEncoding];
                }
                buf.last_bound = seq;
                self.dev.retire(Box::new(staging));
                continue;
            }
            if !append && !writable_in_place(buf, self.dev.completed.load(std::sync::atomic::Ordering::Acquire)) {
                let covers_all = off == 0 && data.len() as u64 >= buf.size;
                match copy_on_write(self.dev.device, buf, covers_all) {
                    Some(new) => {
                        let old = std::mem::replace(buf, new);
                        self.dev.retire(Box::new(old));
                        b.bytes = buf.allocated();
                    }
                    None => {
                        s.stats.bad_args += 1;
                        continue;
                    }
                }
            }
            if let Err(error) = fill(buf, off, data) { eprintln!("[hal-metal] {error}"); s.bad(); }
        }
    }

    fn buffer_readbacks(&mut self, s: &mut Session, req: u32, ranges: &[BufferReadRange]) { self.read_compute_buffers(s, req, ranges); }

    fn buffer_destroy(&mut self, sid: u32, id: Id) {
        if self.buf.get(sid, id.index).is_some_and(|b| b.gen <= id.gen) {
            if let Some(b) = self.buf.remove(sid, id.index) {
                self.dev.retire(Box::new(b));
            }
        }
    }

    fn buffer_evictable(&mut self, sid: u32, id: Id) {
        if let Some(b) = self.buf.get_mut(sid, id.index).filter(|b| b.gen == id.gen) {
            b.evictable = true;
        }
    }

    fn buffer_copy(&mut self, s: &mut Session, src: Id, dst: Id, src_off: u64, dst_off: u64, len: u64) {
        let sid = s.id;
        let (cb, seq) = self.ensure_batch();
        encode_uploads(cb, &mut self.uploads);
        let src_obj = self.buf.get_mut(sid, src.index).filter(|b| b.gen == src.gen).map(|b| {
            b.last_bound = seq;
            b.buffer.as_id()
        });
        let dst_obj = self.buf.get_mut(sid, dst.index).filter(|b| b.gen == dst.gen).map(|b| {
            b.last_bound = seq;
            b.buffer.as_id()
        });
        let (Some(src_obj), Some(dst_obj)) = (src_obj, dst_obj) else { return };
        unsafe {
            let blit: ObjcId = msg_send![cb, blitCommandEncoder];
            if blit != nil {
                let _: () = msg_send![
                    blit,
                    copyFromBuffer: src_obj
                    sourceOffset: src_off
                    toBuffer: dst_obj
                    destinationOffset: dst_off
                    size: len
                ];
                let _: () = msg_send![blit, endEncoding];
            }
        }
    }

    fn buffer_clear(&mut self, s: &mut Session, id: Id, off: u64, len: u64) {
        let sid = s.id;
        let (cb, seq) = self.ensure_batch();
        encode_uploads(cb, &mut self.uploads);
        let Some(dst_obj) = self.buf.get_mut(sid, id.index).filter(|b| b.gen == id.gen).map(|b| {
            b.last_bound = seq;
            b.buffer.as_id()
        }) else { return };
        unsafe {
            let blit: ObjcId = msg_send![cb, blitCommandEncoder];
            if blit != nil {
                let _: () = msg_send![blit, fillBuffer: dst_obj range: NSRange { location: off, length: len } value: 0u8];
                let _: () = msg_send![blit, endEncoding];
            }
        }
    }

    fn texture_copy(&mut self, s: &mut Session, src: Id, dst: Id, p: &TextureCopyParams) {
        let (cb, seq) = self.ensure_batch();
        encode_uploads(cb, &mut self.uploads);
        let Some(src_obj) = frame::texture_obj(&mut self.tex, self.dev.device, s, src, seq) else { return };
        let Some(dst_obj) = frame::texture_obj(&mut self.tex, self.dev.device, s, dst, seq) else { return };
        let src_is_vol = s.textures.get(s.id, src).is_ok_and(|t| t.val.is_volume());
        let dst_is_vol = s.textures.get(s.id, dst).is_ok_and(|t| t.val.is_volume());
        unsafe {
            let blit: ObjcId = msg_send![cb, blitCommandEncoder];
            if blit != nil {
                if src_is_vol || dst_is_vol {
                    let src_origin = MTLOrigin { x: p.src_origin[0] as u64, y: p.src_origin[1] as u64, z: p.src_origin[2] as u64 };
                    let dst_origin = MTLOrigin { x: p.dst_origin[0] as u64, y: p.dst_origin[1] as u64, z: p.dst_origin[2] as u64 };
                    let size = MTLSize { width: p.extent[0] as u64, height: p.extent[1] as u64, depth: p.extent[2] as u64 };
                    let _: () = msg_send![
                        blit,
                        copyFromTexture: src_obj
                        sourceSlice: p.src_layer as u64
                        sourceLevel: p.src_mip as u64
                        sourceOrigin: src_origin
                        sourceSize: size
                        toTexture: dst_obj
                        destinationSlice: p.dst_layer as u64
                        destinationLevel: p.dst_mip as u64
                        destinationOrigin: dst_origin
                    ];
                } else {
                    let src_origin = MTLOrigin { x: p.src_origin[0] as u64, y: p.src_origin[1] as u64, z: 0 };
                    let dst_origin = MTLOrigin { x: p.dst_origin[0] as u64, y: p.dst_origin[1] as u64, z: 0 };
                    let size = MTLSize { width: p.extent[0] as u64, height: p.extent[1] as u64, depth: 1 };
                    for slice_i in 0..p.extent[2] {
                        let _: () = msg_send![
                            blit,
                            copyFromTexture: src_obj
                            sourceSlice: (p.src_layer + p.src_origin[2] + slice_i) as u64
                            sourceLevel: p.src_mip as u64
                            sourceOrigin: src_origin
                            sourceSize: size
                            toTexture: dst_obj
                            destinationSlice: (p.dst_layer + p.dst_origin[2] + slice_i) as u64
                            destinationLevel: p.dst_mip as u64
                            destinationOrigin: dst_origin
                        ];
                    }
                }
                let _: () = msg_send![blit, endEncoding];
            }
        }
    }

    fn texture_generate_mips(&mut self, s: &mut Session, id: Id) {
        let (cb, seq) = self.ensure_batch();
        encode_uploads(cb, &mut self.uploads);
        let Some(obj) = frame::texture_obj(&mut self.tex, self.dev.device, s, id, seq) else { return };
        unsafe {
            let blit: ObjcId = msg_send![cb, blitCommandEncoder];
            if blit != nil {
                let _: () = msg_send![blit, generateMipmapsForTexture: obj];
                let _: () = msg_send![blit, endEncoding];
            }
        }
    }

    fn pipeline_create(&mut self, s: &mut Session, id: Id, dialect: u32, blob: &PipelineBlob, _attr: Attr) -> PipeStatus {
        if dialect != self::dialect::MSL {
            return PipeStatus::Failed(format!("the Metal backend takes MSL, not dialect {dialect}"));
        }
        if blob.desc.compute.len != 0 { return self.create_compute(s, id, blob); }
        let Ok(source) = std::str::from_utf8(blob.code) else { return PipeStatus::Failed("the pipeline source is not utf8".into()) };
        // the same pipeline of the session before (a restart in place): its states, no compile
        let taken = self.kept.iter().position(|c| c.is(source, &blob.desc, blob.render_state)).map(|i| self.kept.swap_remove(i));
        let ready = taken.is_some();
        if ready {
            self.kept_ns = crate::clock_ns();
            s.stats.pipelines_taken += 1;
        }
        let state = pipeline::create(&self.dev, s.id, id, s.font_frames.clone(), source, &blob.desc, blob.render_state, s.string(blob.desc.name).unwrap_or("unnamed"), taken);
        let stats = crate::gpu_prof::source_stats(source).into();
        let prof_source = crate::gpu_prof::keep_sources().then(|| state.source.clone());
        self.pipe.insert(s.id, id.index, pipeline::Pipe { gen: id.gen, state, desc: blob.desc, storage: crate::compute::records(blob.raw, blob.desc.storage_buffers).unwrap_or_default(), bindings: blob.bindings.as_slice().into(), announced: ready, stats, source: prof_source });
        if ready { PipeStatus::Ready } else { PipeStatus::Pending }
    }

    fn pipeline_wanted(&mut self, sid: u32, id: Id) {
        if let Some(pipe) = self.pipe.get(sid, id.index).filter(|p| p.gen == id.gen) {
            self.dev.compiles.hurry(Arc::as_ptr(&pipe.state) as usize);
        }
    }

    /// Only a live graphics pipeline has Metal render states to wait for. Other ids can
    /// take the executor's layout acknowledgement and still require their own base answer.
    fn pipeline_wanted_in(&mut self, s: &mut Session, id: Id, layout: u32, desc: &PipelineLayout) -> bool {
        let Some(pipe) = self.pipe.get(s.id, id.index).filter(|p| p.gen == id.gen) else { return false };
        let count = desc.colors.iter().position(|f| *f == PipelineLayout::ABSENT).unwrap_or(desc.colors.len());
        let mut formats = [MtlFmt::BGRA8_UNORM; 4];
        for (slot, &format) in formats.iter_mut().zip(&desc.colors[..count]) {
            let texture = if format == format::WINDOW_TARGET { frame::embedded_target(s, desc.window).unwrap_or(Id::NONE) } else { Id::NONE };
            *slot = frame::attachment_format(s, texture, format);
        }
        let samples = match desc.samples {
            n @ (2 | 4 | 8) if self.info.msaa & u32::from(n) != 0 => n,
            _ => 1,
        };
        let depth = if desc.depth == PipelineLayout::ABSENT {
            MtlFmt::INVALID
        } else if format::is_depth(desc.depth) {
            mtl_format(desc.depth).unwrap_or(MtlFmt::DEPTH32_FLOAT)
        } else {
            MtlFmt::DEPTH32_FLOAT
        };
        pipe.state.want_layout(&self.dev, layout, &formats[..count], depth, samples);
        true
    }

    fn pipeline_destroy(&mut self, sid: u32, id: Id) -> bool {
        if self.compute.get(sid, id.index).is_some_and(|p| p.gen <= id.gen) {
            return self.compute.remove(sid, id.index).is_some_and(|p| !p.announced);
        }
        if self.pipe.get(sid, id.index).is_some_and(|p| p.gen <= id.gen) {
            return self.pipe.remove(sid, id.index).is_some_and(|p| !p.announced);
        }
        false
    }

    fn frame(&mut self, s: &mut Session, sid: u32, target: Id, kind: u32, packet: u32, view: &CmdView, now: u64) -> Option<exec::SubmittedFrame> {
        let mut scratch = std::mem::take(&mut self.frame_scratch);
        let submitted = self.encode_frame(s, sid, target, kind, packet, view, now, &mut scratch);
        self.frame_scratch = scratch;
        submitted
    }

    fn snapshot(&mut self, s: &mut Session, window: Id, req: u32) {
        self.readback_window(s, window, req);
    }

    fn window_copy(&mut self, s: &mut Session, window: Id, texture: Id, req: u32) {
        self.copy_window(s, window, texture, req);
    }

    fn window_closed(&mut self, sid: u32, id: Id) {
        self.native_windows.close(sid, Some(id));
        super::shell::on_main(move || super::media::layers::close_window(sid, id));
        if sid == HOST {
            self.drop_overlay(id);
            if let Some(Some(composed)) = self.badged.remove(&id.index) { self.dev.retire(Box::new(composed.tex)); }
        }
        if let Some(w) = self.win.remove(sid, id.index) {
            self.dev.retire(Box::new(w.tex));
        }
        self.layer_sizes.remove(&(sid, id.index));
    }

    fn window_overlay(&mut self, s: &mut Session, id: Id, rect: Option<[f32; 4]>, layer: Id, now: u64) {
        self.set_overlay(s, id, rect, layer, now);
    }

    /// Panels and window layers are composed here (`set_overlay`, `composite_overlay`,
    /// `copy_layer_image`), over the base frame kept for them.
    fn overlays(&self) -> bool { true }
    fn layers(&self) -> bool { true }

    fn badge_layer(&mut self, window: Id, on: bool) {
        if on {
            self.badged.entry(window.index).or_insert(None);
        } else if let Some(Some(composed)) = self.badged.remove(&window.index) {
            self.dev.retire(Box::new(composed.tex));
        }
    }

    fn badges(&self) -> bool {
        self.shell.is_some() && cfg!(target_os = "macos")
    }

    fn window_lent(&mut self, sid: u32, id: Id, host: Id, attach: bool) {
        if attach {
            self.window_aliases.insert((sid, id), host);
        } else {
            self.window_aliases.remove(&(sid, id));
            self.pick_pending.retain(|(s, w)| *s != sid || *w != id);
        }
        if let Some(shell) = self.shell {
            shell.lend(host, if attach { sid } else { HOST }, if attach { id } else { host });
        }
    }

    fn media(&mut self, s: &mut Session, c: &crate::cmds::HalCmd) -> bool {
        if let crate::cmds::HalCmd::NativeLayerDestroy { id } = c { self.native_windows.destroyed(s.id, *id); }
        let now = crate::clock_ns();
        self.media.command(&mut media::MetalSink { dev: &self.dev, tex: &mut self.tex, now }, s, c)
    }

    fn os(&mut self, sid: u32, cmd: OsCmd) -> bool {
        match self.shell {
            Some(shell) => {
                shell.command(sid, cmd);
                true
            }
            None => false,
        }
    }
}

impl Metal {
    /// A lost device is made again: the sessions heard `DeviceLost` (a failure that took the
    /// device, the system's removal notice or a simulated loss), then `exec::device_reset` runs
    /// until a device can be made (tried again after a doubling wait, logged once per loss).
    fn recover(&mut self, world: &mut World) {
        if self.simulate_at_ns.is_some_and(|t| crate::clock_ns() >= t) {
            self.simulate_at_ns = None;
            self.simulate = true;
        }
        let simulated = std::mem::take(&mut self.simulate);
        let removed = self.removed.swap(false, std::sync::atomic::Ordering::AcqRel);
        if !(simulated || removed || self.lost_posted) {
            return;
        }
        if !self.lost_posted {
            exec::device_lost(world);
            self.lost_posted = true;
        }
        if self.reset_failures == 0 && self.retry_ns == 0 {
            eprintln!("[hal-metal] device generation {} lost{}; making a new one", world.device_generation, if removed { " (removed)" } else { "" });
        }
        let now = crate::clock_ns();
        if now < self.retry_ns {
            return;
        }
        if exec::device_reset(self, world) {
            eprintln!("[hal-metal] device generation {} on {:?}{}", world.device_generation, self.dev.name,
                if self.reset_failures > 0 { format!(" after {} attempts", self.reset_failures + 1) } else { String::new() });
            self.lost_posted = false;
            self.retry_ns = 0;
            self.reset_failures = 0;
        } else {
            self.retry_ns = now + (RESET_RETRY_NS << self.reset_failures.min(5)).min(RESET_RETRY_MAX_NS);
            self.reset_failures += 1;
        }
    }
}

impl exec::DeviceReset for Metal {
    fn replace_device(&mut self, world: &mut World) -> Result<(), String> {
        let _pool = Pool::new();
        let dev = Device::new(self.dev.mailbox.fresh()).ok_or("no Metal device")?;
        // The old device's work: what was encoded is committed, its threads stop, its command
        // buffers run out (bounded) and what they answer is delivered before the tables are
        // emptied; what answers later comes through its mailbox (`retired`), after the reset.
        self.end_session_batch(world, HOST);
        self.dev.stop_workers();
        if !self.dev.settle(OLD_DEVICE_SETTLE) {
            eprintln!("[hal-metal] device reset: the old device's work still runs after {OLD_DEVICE_SETTLE:?}; its answers come later");
        }
        self.drain(world);
        let old = std::mem::replace(&mut self.dev, dev);
        self.retired.push(old.mailbox.clone());
        // the old device's objects go; the tables keep their entries, and the next frames make
        // window targets, twins and the arena again on the new device
        self.tex.clear();
        self.buf.clear();
        self.win.clear();
        self.restores.clear();
        for composed in self.badged.values_mut() {
            *composed = None;
        }
        for overlay in self.overlays.values_mut() {
            overlay.device_replaced();
        }
        self.frame_drawable = None;
        self.uploads.clear();
        self.batch = None;
        self.capture = None;
        self.leases = Default::default();
        self.kept.clear();
        self.depth_only_seen.clear();
        self.work_ahead_seen.clear();
        self.pick_pending.clear();
        self.pass_targets.clear();
        self.twinned = false;
        self.prof.clear();
        self.prof_key = None;
        drop(old);
        // what draws with the device draws with the new one: the windows' layers, the native
        // layers' segments, the video players
        let device = self.dev.device;
        self.watched.store(device as usize, std::sync::atomic::Ordering::Release);
        if let Some(shell) = self.shell {
            shell.device_replaced(device);
        }
        self.native_windows.device_replaced(device);
        self.media.device_replaced(device);
        self.info.set_device_name(&self.dev.name);
        self.info.uniform_align = device_uniform_align(device);
        self.info.device_kind = if self.dev.unified_memory { device_kind::INTEGRATED } else { device_kind::DISCRETE };
        Ok(())
    }

    fn rebuild_pipelines(&mut self, world: &mut World) {
        // each pipeline compiles again from its session's own copy of what it was made from;
        // its first answer ends its pending count, as on its first create
        let pipes: Vec<(u32, u32, u32, bool)> = self.pipe.iter().map(|(k, p)| (k.0, k.1, p.gen, p.announced))
            .chain(self.compute.iter().map(|(k, p)| (k.0, k.1, p.gen, p.announced))).collect();
        self.pipe.clear();
        self.compute.clear();
        for (sid, index, gen, announced) in pipes {
            let Some(s) = world.session_mut(sid) else { continue };
            let id = Id::new(index, gen);
            let Ok(entry) = s.pipelines.get(sid, id) else { continue };
            let bytes = entry.val.blob.clone();
            let Some(blob) = PipelineBlob::parse(&bytes) else { continue };
            if announced {
                s.pipelines_pending += 1;
            }
            if let PipeStatus::Failed(error) = self.pipeline_create(s, id, dialect::MSL, &blob, Attr::default()) {
                s.pipelines_pending = s.pipelines_pending.saturating_sub(1);
                s.events.pipeline_failed(id, error.as_bytes());
            }
        }
    }
}

/// The system's notice that a GPU went away (an external GPU unplugged): the device the backend
/// draws with (`watched`) is lost (`removed`) and the HAL wakes to make another (through a
/// mailbox of its own, which nothing pushes to: it only rouses the pump).
#[cfg(target_os = "macos")]
struct RemovalObserver(RcObjcId);

#[cfg(target_os = "macos")]
impl RemovalObserver {
    fn new(watched: Arc<std::sync::atomic::AtomicUsize>, removed: Arc<std::sync::atomic::AtomicBool>, mailbox: Mailbox) -> Option<RemovalObserver> {
        let handler = objc_block!(move |device: ObjcId, name: ObjcId| {
            let gone: BOOL = unsafe { msg_send![name, isEqualToString: MTLDeviceWasRemovedNotification] };
            if gone == YES && device as usize == watched.load(std::sync::atomic::Ordering::Acquire) {
                removed.store(true, std::sync::atomic::Ordering::Release);
                mailbox.wake(HOST);
            }
        });
        let mut observer: ObjcId = nil;
        let devices = unsafe { MTLCopyAllDevicesWithObserver(&mut observer, &handler as *const _ as *const std::ffi::c_void) };
        if devices != nil {
            let () = unsafe { msg_send![devices, release] };
        }
        NonNull::new(observer).map(RcObjcId::from_unowned).map(RemovalObserver)
    }
}

#[cfg(target_os = "macos")]
impl Drop for RemovalObserver {
    fn drop(&mut self) {
        unsafe { MTLRemoveDeviceObserver(self.0.as_id()) };
    }
}

/// What a real window's layer holds (`Metal::layer_sizes`): its drawables' size, how many it
/// keeps (`maximumDrawableCount`) and the bytes of each (the drawable texture's `allocatedSize`).
#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) struct LayerSize {
    pub gen: u32,
    pub w: u32,
    pub h: u32,
    pub drawables: u64,
    pub drawable_bytes: u64,
}

/// A window's ledger row: what the offscreen target holds.
pub(crate) fn window_row(index: u32, gen: u32, bytes: u64, w: u32, h: u32, now: u64, frame: u64) -> LedgerEntry {
    LedgerEntry {
        kind: Kind::Window,
        detail: "window surface",
        index,
        gen,
        bytes,
        format: format::BGRA8,
        width: w,
        height: h,
        mips: 1,
        attr: Attr::default(),
        created_ns: now,
        created_frame: frame,
        last_used_frame: 0,
        last_used_ns: 0,
        objects: 1,
        note: "",
    }
}
