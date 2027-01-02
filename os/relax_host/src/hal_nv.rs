//! The HAL's channel backend (Slice 6C): `Direct3dChannel` draws every session's frames on a
//! hardware channel of the session's own, in the session's own GPU address space, into swap
//! chains of raw VRAM.
//!
//! HAL hooks record commands and try to submit them without waiting. The worker advances
//! each owner's resource jobs in FIFO order. Window-only frames can supersede an earlier
//! unsent frame. A session above its queue budget waits on its own submitting thread.
//!
//! On a GB202 the sessions' channels are one queue in one address space. A fault there, or a
//! display whose flips keep failing, loses the device for all of them: they hear `DeviceLost`,
//! the worker boots the device again after a growing wait, and they hear `DeviceReset`.

use crate::nv_bridge::{self, AllocKind, GpuBridgeState, HalOp, HalOut, HalTask, ReadSource, Step, Wait, WriteKind};
use makepad_hal::buffers::{self, CmdView, PipelineBlob};
use makepad_hal::direct::{match_mode_rate, normalize_modes, parse_mode_string, DisplayCommand, LinuxDisplayOutput, LinuxDisplayScreen, LinuxDisplaySnapshot, VirtualDisplay, VIRTUAL_OUTPUT};
use makepad_hal::exec::{self, Gpu, PipeStatus, SubmittedFrame};
use makepad_hal::ledger::Kind;
use makepad_hal::session::{BufferObj, Session, TextureObj, World, HOST};
use makepad_hal::types::*;
use makepad_hal::{Backend, BackendCtx, FastMap, Pixels, SessionBells, WindowRead};
use makepad_os_nv::eng3d::{Blend, BlendFactor, BlendOp, Compare, Cull, Push3d, RasterState, Stage, StageCode, VertexAttr, VertexStream};
use makepad_os_nv::gfx_bin::{block, checked_runs, texture_rect_bytes, BankCopy, DrawBounds, DrawBoundsCause, NvDrawBinary};
use makepad_os_nv::pushbuf::{split_methods, PushBuf};
use makepad_os_nv::recovery::{FlipRetry, Recovery};
use makepad_os_nv::surface::{Surface3d, SurfaceFormat, MAX_SURFACE_DIM, SWAP_BUFS};
use makepad_os_nv::tic::{self, Tic, Tsc, TscAddress, TscFilter};
use makepad_os_nv::disp_gb202::{DisplayInventory, ModesetOutcome, ScanoutMode};
use makepad_os_nv::{GpuPtr, NvTransport, OutputMode, PinnedId};
use std::cell::RefCell;
use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::future::{poll_fn, Future};
use std::pin::Pin;
use std::rc::Rc;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::sync::mpsc::{self, Receiver, Sender, SyncSender, TrySendError};
use std::sync::{Arc, Mutex, MutexGuard};
use std::thread::JoinHandle;
use std::task::{Context, Poll, Waker};

mod cursor;
mod frame_completion;
use frame_completion::{FrameCompletions, ScreenHandoff};

mod remote_input;
pub(crate) use remote_input::inject_desktop;
#[cfg(feature = "cpu-gop")]
pub(crate) use remote_input::{inject_button, inject_key, inject_pointer, inject_scroll};

mod vram_wait;
use vram_wait::VramWait;

mod window_use;
use window_use::WindowUse;

/// A session's owner id on the bridge: its channel, quota and buffers go by it.
const OWNER_BASE: u64 = 0x6C00_0000_0000_0000;
const EMBEDDED_SURFACES: makepad_hal::session::SurfaceSpec = makepad_hal::session::SurfaceSpec {
    slots: SWAP_BUFS as u32, format: format::BGRA8,
};
/// Each staging ring fits at least one full row of the widest float texture.
pub(crate) const STAGING_BYTES: usize = (16 * MAX_SURFACE_DIM as usize).next_multiple_of(4096);
const STAGE_ALIGN: usize = 64;
// ce_copy emits 5 address words, 2 length words and 2 launch words per line.
const _: () = assert!(STAGING_BYTES <= makepad_os_nv::ce::CE_MAX_LINE as usize);
const UPLOAD_BATCH: usize = (makepad_os_nv::DOMAIN_PUSHBUF_BYTES / 4 - makepad_os_nv::pushbuf::FENCE_TAIL_WORDS) / 9;
/// Texture headers a session's pool starts with; the worker doubles it when an index passes it.
const TIC_FIRST: u32 = 128;
/// The sampler pool: each filter with each address mode (`sampler_index`).
const SAMPLERS: u32 = 8;
/// Where a draw's constant bank starts in the frame's buffer of them.
const BANK_ALIGN: usize = 256;
const CONSTS_FIRST: u64 = 16 << 10;
/// Jobs the worker's queue holds; a full one leaves the job with its session until a later step.
const JOB_QUEUE: usize = 256;
/// Where the uniform ranges of a batch may start. The banks are copied, so only words matter.
const UNIFORM_ALIGN: u32 = 16;
const ENOMEM: i32 = 12;
const ENODEV: i32 = 19;

// `Draw::uniforms` holds the blocks after the pass's, in the containers' block order.
const _: () = assert!(block::PASS == 0);
const _: () = assert!(block::DRAW_CALL == 1 + uniform_slot::DRAW_CALL as u16);
const _: () = assert!(block::DRAW_LIST == 1 + uniform_slot::DRAW_LIST as u16);
const _: () = assert!(block::DYN == 1 + uniform_slot::DYN as u16);
const _: () = assert!(block::SCOPE == 1 + uniform_slot::SCOPE as u16);

static SECTIONS: AtomicU64 = AtomicU64::new(0);
static WAITS_UNDER_LOCK: AtomicU64 = AtomicU64::new(0);
static WORKER_WAITS: AtomicU64 = AtomicU64::new(0);
static JOBS_SENT: AtomicU64 = AtomicU64::new(0);
static JOBS_DONE: AtomicU64 = AtomicU64::new(0);
static DEFERRED: AtomicU64 = AtomicU64::new(0);
const STALL_NS: u64 = 500_000_000;
const STALL_LINES: u32 = 40;
static INFO: Mutex<BTreeMap<u32, SessionInfo>> = Mutex::new(BTreeMap::new());
static BOOT_SPLASH_SESSION: AtomicU32 = AtomicU32::new(0);
static ON_APP_FIRST_FRAME: Mutex<Option<fn(u64)>> = Mutex::new(None);
static ON_APP_FIRST_FRAME_ARMED: AtomicBool = AtomicBool::new(false);

/// Register `sid` as the active bare-metal boot splash session (`0` clears boot handoff mode).
#[cfg(feature = "selftest")]
pub fn set_boot_splash_session(sid: u32) {
    BOOT_SPLASH_SESSION.store(sid, Ordering::Release);
}

/// Register a callback for the first application frame. On a native display
/// the completed window must also have taken direct scanout.
///
/// Called on the HAL pump thread outside `GPU_BRIDGE`; the callback must be lock-free and
/// non-reentrant (for example `BootProgressChannel::notify_app_first_frame`).
pub fn on_app_first_frame_callback(cb: fn(u64)) {
    *lock(&ON_APP_FIRST_FRAME) = Some(cb);
    ON_APP_FIRST_FRAME_ARMED.store(true, Ordering::Release);
}

/// Clear the registered first-frame handoff callback.
#[allow(dead_code)]
pub fn clear_app_first_frame_callback() {
    ON_APP_FIRST_FRAME_ARMED.store(false, Ordering::Release);
    *lock(&ON_APP_FIRST_FRAME) = None;
}

/// Map HAL `Draw::BLEND` + `PipelineDesc::blend` bitflags (`RAW`, `ADD`, `MAX`) to NVCE97
/// `RasterState::blend`, matching the Vulkan, Metal, and GL HAL backends identically.
fn resolve_blend(draw_flags: u32, pipe_blend: u32) -> Option<Blend> {
    if draw_flags & Draw::BLEND == 0 || pipe_blend & pipeline_blend::RAW != 0 {
        return None;
    }
    let op = if pipe_blend & pipeline_blend::MAX != 0 { BlendOp::Max } else { BlendOp::Add };
    let dst = if pipe_blend & pipeline_blend::ADD != 0 { BlendFactor::One } else { BlendFactor::OneMinusSrcAlpha };
    Some(Blend {
        color_op: op,
        src_color: BlendFactor::One,
        dst_color: dst,
        alpha_op: op,
        src_alpha: BlendFactor::One,
        dst_alpha: dst,
    })
}

/// What the backend counted since the image started.
#[cfg(feature = "selftest")]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Stats {
    /// Stretches under the HAL's lock that had the bridge.
    pub sections: u64,
    /// Fence waits the device entered inside them: none, or the rule above is broken.
    pub waits_under_lock: u64,
    /// Fence waits in HAL, screen and raw-domain bridge sections.
    pub waits_under_bridge: u64,
    /// Sleeps on the transport's fence interrupt, outside both locks.
    pub worker_waits: u64,
    pub jobs_sent: u64,
    pub jobs_done: u64,
    /// Times a step left work queued: the bridge was taken, the GPU had no room, a target was
    /// still read, or the worker's queue was full.
    pub deferred: u64,
}

#[cfg(feature = "selftest")]
pub fn stats() -> Stats {
    let get = |a: &AtomicU64| a.load(Ordering::Relaxed);
    Stats { sections: get(&SECTIONS), waits_under_lock: get(&WAITS_UNDER_LOCK), waits_under_bridge: get(&nv_bridge::WAITS_UNDER_BRIDGE), worker_waits: get(&WORKER_WAITS), jobs_sent: get(&JOBS_SENT), jobs_done: get(&JOBS_DONE), deferred: get(&DEFERRED) }
}

/// A session as the backend last saw it in a step.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct SessionInfo {
    pub host_soft: u64,
    pub host_bytes: u64,
    pub slowed_batches: u64,
    pub superseded_frames: u64,
    pub buffer_uploads: u64,
    pub owner: u64,
    /// The hardware id of its channel, once it has one.
    pub chid: Option<u32>,
    /// Frames its swap chains have shown.
    pub flips: u64,
    /// Frames answered, and those of them that were a window's and drawn.
    pub frames_done: u64,
    pub frames_shown: u64,
    /// Where its channel stopped on a GPU MMU fault.
    pub fault: Option<u64>,
}

#[cfg(feature = "selftest")]
pub fn session_info(sid: u32) -> Option<SessionInfo> {
    lock(&INFO).get(&sid).copied()
}

// The gate takes ownership of the exact words already submitted. Normal sessions do not
// copy or decode their pushbuffers to collect a trace.
static CAPTURE_SESSION: AtomicU64 = AtomicU64::new(u64::MAX);
static WINDOW_RING: Mutex<Option<(usize, Vec<u32>)>> = Mutex::new(None);

#[cfg(feature = "selftest")]
pub(crate) fn capture_window_ring(sid: u32) {
    *lock(&WINDOW_RING) = None;
    CAPTURE_SESSION.store(u64::from(sid), Ordering::Release);
}

#[cfg(feature = "selftest")]
pub(crate) fn take_window_ring() -> Option<(usize, Vec<u32>)> {
    CAPTURE_SESSION.store(u64::MAX, Ordering::Release);
    lock(&WINDOW_RING).take()
}

// Count worker turns that observe the watched window's hardware fence complete before
// its FrameDone reaches the HAL event queue. A zero is possible on synchronous completion.
static WATCH_SESSION: AtomicU64 = AtomicU64::new(u64::MAX);
static WATCH_FENCE: AtomicU64 = AtomicU64::new(0);
static READY_TURNS: AtomicU64 = AtomicU64::new(0);
static WATCH_ANSWERED: AtomicU64 = AtomicU64::new(0);

#[cfg(feature = "selftest")]
pub(crate) fn watch_frame(sid: u32) {
    WATCH_FENCE.store(0, Ordering::Relaxed);
    READY_TURNS.store(0, Ordering::Relaxed);
    WATCH_ANSWERED.store(0, Ordering::Relaxed);
    WATCH_SESSION.store(u64::from(sid), Ordering::Release);
}

#[cfg(feature = "selftest")]
pub(crate) fn ready_frame_turns() -> Option<u64> {
    WATCH_SESSION.store(u64::MAX, Ordering::Release);
    (WATCH_ANSWERED.load(Ordering::Acquire) != 0).then(|| READY_TURNS.load(Ordering::Acquire))
}

pub fn owner_of(sid: u32) -> u64 {
    OWNER_BASE | u64::from(sid)
}

/// A cached draw and a newly submitted pipeline must pass the same channel's checks.
pub(crate) fn decode_draw(code: &[u8]) -> Result<NvDrawBinary, makepad_os_nv::NvError> {
    #[cfg(feature = "cpu-gop")]
    if nv_bridge::cpu_gop_active() {
        return NvDrawBinary::decode_software(code);
    }
    NvDrawBinary::decode(code)
}

/// The entry of the sampler pool for a filter and an address mode.
fn sampler_index(filter: TscFilter, address: TscAddress) -> u32 {
    4 * (filter as u32 - 1) + address as u32
}

fn sampler_pool() -> Vec<u8> {
    let mut pool = vec![0u8; 32 * SAMPLERS as usize];
    for filter in [TscFilter::Point, TscFilter::Linear] {
        for address in [TscAddress::Wrap, TscAddress::Mirror, TscAddress::ClampToEdge, TscAddress::Border] {
            pool[32 * sampler_index(filter, address) as usize..][..32].copy_from_slice(&tic::entry_bytes(&Tsc::new(filter, address).encode()));
        }
    }
    pool
}

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
}

/// A stretch under the HAL's lock with the bridge, if no one holds it: `f` calls only what
/// never waits, and the device's count of fence waits across it says whether that held.
fn section<R>(f: impl FnOnce(&mut GpuBridgeState) -> R) -> Option<R> {
    let mut guard = nv_bridge::try_bridge()?;
    let st = guard.as_mut()?;
    let before = st.fence_waits();
    let r = f(st);
    SECTIONS.fetch_add(1, Ordering::Relaxed);
    let waits = st.fence_waits() - before;
    WAITS_UNDER_LOCK.fetch_add(waits, Ordering::Relaxed);
    nv_bridge::WAITS_UNDER_BRIDGE.fetch_add(waits, Ordering::Relaxed);
    Some(r)
}

/// A session id and which session of that id: answers for an earlier one are dropped.
type Tag = (u32, u32);

#[derive(Clone, Copy)]
enum Store {
    /// Its job is with the worker.
    Queued,
    Ready { handle: u32, ptr: GpuPtr },
    Failed,
}

impl Store {
    fn of(result: Result<(u32, GpuPtr), i32>) -> Store {
        match result {
            Ok((handle, ptr)) => Store::Ready { handle, ptr },
            Err(_) => Store::Failed,
        }
    }
    fn ptr(&self) -> Option<GpuPtr> {
        match self {
            Store::Ready { ptr, .. } => Some(*ptr),
            _ => None,
        }
    }
    fn handle(&self) -> Option<u32> {
        match self {
            Store::Ready { handle, .. } => Some(*handle),
            _ => None,
        }
    }
}

/// Shared publication and reader fences of one image.
struct AtlasState {
    store: Store,
    /// Last update recorded, and the last update handed to the owner's GPU.
    recorded: u64,
    submitted: u64,
    fence: u64,
    /// A child's window: its own frame being handed over, and its parent's frames sampling it.
    used: WindowUse,
}

impl AtlasState {
    fn new(store: Store, update: u64) -> AtlasState {
        AtlasState { store, recorded: update, submitted: update, fence: 0, used: WindowUse::default() }
    }
}

struct AtlasSource {
    state: Mutex<AtlasState>,
    w: u32,
    h: u32,
    format: SurfaceFormat,
    /// A child's window (`World::create_embedded`): its session draws frames into it while
    /// its parent samples it, so their uses are kept (`AtlasState::used`).
    window: bool,
}

impl AtlasSource {
    /// No frame of another session reads it any more.
    fn reads_done(&self, st: &mut GpuBridgeState) -> bool {
        let mut state = lock(&self.state);
        !state.used.capturing() && (st.shared_graphics_queue()
            || state.used.reads_done(|owner| st.hal_poll(owner).map(|(done, fault)| (done, fault.is_some()))))
    }
}

struct Borrow {
    source: Arc<AtlasSource>,
    store: Store,
    tic: Option<u32>,
    // Source revision and available quota when the last Share was issued.
    attempt: Option<(u64, u64)>,
}

struct Tex {
    source: Arc<AtlasSource>,
    retiring: bool,
    store: Store,
    /// Its entry in the session's texture header pool, when it is sampled.
    tic: Option<u32>,
}

impl Tex {
    fn surface(&self) -> Option<Surface3d> {
        let ptr = self.store.ptr()?;
        let AtlasSource { w, h, format, .. } = *self.source;
        Surface3d::image(ptr, w, h, format).ok()
    }
}

struct Buf {
    size: u64,
    store: Store,
    /// A uniform buffer's bytes: draws copy them into their banks, the GPU never reads them.
    cpu: Option<Vec<u8>>,
}

struct Pipe {
    bin: NvDrawBinary,
    label: makepad_hal::types::StrId,
    blend: u32,
    refused_linear_float: bool,
    copies: Vec<BankCopy>,
    attrs: Vec<VertexAttr>,
    /// The vertex and the fragment program, read-only in the session's address space.
    code: [Store; 2],
}

struct Win {
    w: u32,
    h: u32,
    /// Its swap chain (the handle; no address).
    swap: Store,
    /// Pre-zeroed scratch transferred to the presenter on direct selection.
    screen_scratch: Option<Store>,
    /// Chains of earlier sizes, freed when the new one is there.
    old: Vec<u32>,
    /// How many frames this swap chain has presented.
    presented: u64,
}

#[derive(Clone, Copy)]
enum Dst {
    Tex(Id),
    Buf(Id),
    Pipe(Id),
    Win(Id),
}

/// What a session gives its GPU, in the order it said it.
enum Op {
    Upload { dst: Id, at: u64, bytes: Vec<u8>, sent: usize },
    UploadRect { dst: Id, x: u32, y: u32, row_bytes: u32, rows: u32, bytes: Vec<u8>, sent_rows: u32, update: u64 },
    Frame(Box<FrameRec>),
    Cursor(cursor::Capture),
    Undrawn { target: Id, kind: u32, frame: u64 },
    Completion,
    Unshare((u32, Id)),
    /// The object goes once everything before this that draws with it has been submitted.
    Drop(Dst),
}

/// A frame as `frame` copied it: ids, state and every draw's constant bank, complete. Its
/// method words are made when it is handed over, when every address in them is known.
impl Op {
    fn host_bytes(&self) -> u64 {
        use std::mem::size_of;
        match self {
            Op::Upload { bytes, .. } | Op::UploadRect { bytes, .. } => bytes.capacity() as u64,
            Op::Frame(f) => (size_of::<FrameRec>() + f.consts.capacity() + f.draws.capacity() * size_of::<DrawRec>()
                + f.passes.capacity() * size_of::<PassRec>() + f.ranges.capacity() * size_of::<[u32; 2]>()
                + f.pending_samples.capacity() * size_of::<Sample>() + f.borrows.capacity() * size_of::<FrameBorrow>()) as u64,
            Op::Undrawn { .. } => size_of::<(Id, u32, u64)>() as u64,
            _ => 0,
        }
    }

    /// The answer it needs without having been drawn, where it is a frame.
    fn undrawn(&self) -> Option<InFlight> {
        let (target, kind, frame) = match self {
            Op::Frame(rec) => (rec.target, rec.kind, rec.frame),
            Op::Undrawn { target, kind, frame } => (*target, *kind, *frame),
            _ => return None,
        };
        Some(InFlight { target, kind, frame, fence: 0, swap: None, lent: false })
    }
}

enum Sample {
    Local(Id),
    Borrow(usize),
}

struct FrameBorrow {
    key: (u32, Id),
    update: u64,
    tried: bool,
    ready: bool,
}

struct FrameRec {
    pending_samples: Vec<Sample>,
    borrows: Vec<FrameBorrow>,
    target: Id,
    kind: u32,
    frame: u64,
    /// It has a pass that draws into the target window.
    window: bool,
    /// The target is a child's window: the texture its parent samples.
    lent: Option<Id>,
    passes: Vec<PassRec>,
    draws: Vec<DrawRec>,
    ranges: Vec<[u32; 2]>,
    consts: Vec<u8>,
}

struct PassRec {
    color: [Id; 4],
    depth: Id,
    load: [u8; 5],
    clear: [[f32; 4]; 4],
    clear_depth: f32,
    viewport: [f32; 4],
    draws: (usize, usize),
}

struct DrawRec {
    pending_samples: (usize, usize),
    pipeline: Id,
    vb: Id,
    ib: Id,
    index: [u32; 2],
    inst: Inst,
    ranges: (usize, usize),
    /// Its bank in the frame's `consts`: offset and bytes.
    bank: (usize, usize),
    scissor: [f32; 4],
    flags: u32,
}

/// The frame being handed over, across the steps that takes when the GPU is busy.
struct Flight {
    back: Option<(u32, Surface3d)>,
    /// A child's window: the texture its parent samples, drawn in place of a swap chain's back.
    lent: Option<Surface3d>,
    consts_at: GpuPtr,
    consts_slot: Option<usize>,
    consts_sent: usize,
    words: Option<PushBuf>,
    /// Where each submission of the words ends.
    cuts: Vec<usize>,
    next: usize,
    fence: u64,
}

struct InFlight {
    target: Id,
    kind: u32,
    frame: u64,
    fence: u64,
    /// A completed draw can only present the swap it was submitted to.
    swap: Option<u32>,
    /// It was drawn into a child's window: its parent shows it.
    lent: bool,
}

#[derive(Clone, Copy)]
struct Opened {
    quota: u64,
    staging: PinnedId,
    tsc: GpuPtr,
    tic: GpuPtr,
    tic_entries: u32,
}

/// Indices of a pool: the lowest free one first.
#[derive(Default)]
struct Pool {
    free: Vec<u32>,
    retiring: VecDeque<(u64, u32)>,
    next: u32,
}

impl Pool {
    fn take(&mut self) -> u32 {
        self.free.pop().unwrap_or_else(|| {
            self.next += 1;
            self.next - 1
        })
    }
    fn reclaim(&mut self, done: u64) {
        while let Some(&(fence, index)) = self.retiring.front() {
            if fence > done { break }
            self.retiring.pop_front();
            self.give(index);
        }
    }

    fn give(&mut self, index: u32) {
        self.free.push(index);
        self.free.sort_unstable_by(|a, b| b.cmp(a));
    }
}

/// FIFO of submitted byte ranges. Wrap padding is free as soon as the
/// last submission on the old side of the wrap retires.
#[derive(Default)]
pub(crate) struct StagingRing {
    used: usize,
    fence: u64,
    chunks: VecDeque<(usize, usize, u64)>,
}

impl StagingRing {
    pub(crate) fn oldest(&self) -> Option<u64> {
        self.chunks.front().map(|&(_, _, f)| f)
    }

    pub(crate) fn retired(&mut self, completed: u64) -> Option<std::ops::Range<usize>> {
        if self.oldest()? > completed { return None }
        self.chunks.pop_front().map(|(start, end, _)| start..end)
    }

    pub(crate) fn room(&mut self, n: usize, completed: u64) -> Option<usize> {
        while self.retired(completed).is_some() {}
        let Some(&(tail, _, _)) = self.chunks.front() else {
            self.used = 0;
            return (n <= STAGING_BYTES).then_some(0);
        };
        let head = self.used.next_multiple_of(STAGE_ALIGN);
        if self.used <= tail {
            return (head + n <= tail).then_some(head);
        }
        if head + n <= STAGING_BYTES { Some(head) } else { (n <= tail).then_some(0) }
    }

    fn limit(&self, at: usize) -> usize {
        self.chunks.front().filter(|&&(tail, _, _)| at < tail).map_or(STAGING_BYTES, |&(tail, _, _)| tail)
    }

    pub(crate) fn commit(&mut self, at: usize, end: usize, fence: u64) {
        debug_assert!(at <= end && end <= self.limit(at));
        self.chunks.push_back((at, end, fence));
        self.used = end;
        self.fence = fence;
    }
}

/// One allocation, with independently retired banks for successive frames.
/// Domain fences cover both the constant upload and the GR work consuming it.
struct ConstRing {
    handle: u32,
    base: GpuPtr,
    stride: u64,
    fences: [u64; SWAP_BUFS],
    next: usize,
}

impl ConstRing {
    fn available(&self, completed: u64) -> Option<(usize, GpuPtr)> {
        let i = (0..SWAP_BUFS).map(|k| (self.next + k) % SWAP_BUFS).find(|&i| self.fences[i] <= completed)?;
        Some((i, GpuPtr(self.base.0 + self.stride * i as u64)))
    }
}

#[derive(Clone, Copy)]
enum Key {
    Zero,
    Tex(Id),
    Buf(Id),
    /// The buffer of a frame's constant banks, of this many bytes.
    Consts(u64),
    /// Pre-zeroed direct-scanout scratch for window `(id, w, h)`.
    ScreenScratch(Id, u32, u32),
}

#[derive(Clone, Copy)]
struct TicEntry {
    format: SurfaceFormat,
    index: u32,
    w: u32,
    h: u32,
}

/// What the worker does, each answered with one `Done` (but those without a session).
enum Job {
    Open { tag: Tag, owner: u64 },
    Store { tag: Tag, owner: u64, key: Key, bytes: u64, tic: Option<TicEntry> },
    Share { tag: Tag, owner: u64, from: u64, handle: u32, key: (u32, Id), tic: TicEntry },
    Unshare { tag: Tag, owner: u64, handle: u32, tic: Option<u32> },
    Code { tag: Tag, owner: u64, id: Id, images: [Vec<u8>; 2] },
    Swap { tag: Tag, owner: u64, window: Id, w: u32, h: u32 },
    Free { tag: Tag, owner: u64, handles: Vec<u32>, swaps: Vec<u32>, tic: Option<u32> },
    Close { tag: Tag, owner: u64 },
    ReadFront { tag: Tag, owner: u64, source: ReadSource, reply: Sender<Option<Pixels>> },
    /// Boot the lost device again, and wake these sessions for the answer.
    Restart { wake: Vec<u32>, reply: Sender<Result<Screen, String>> },
    /// A session waits for the GPU: look at who does.
    Watch,
    Interrupt(Result<u32, makepad_os_nv::NvError>),
    Stop,
}

impl Job {
    fn identity(&self) -> Option<(u64, Tag)> {
        match self {
            Self::Open { owner, tag } | Self::Store { owner, tag, .. } | Self::Share { owner, tag, .. }
            | Self::Unshare { owner, tag, .. } | Self::Code { owner, tag, .. } | Self::Swap { owner, tag, .. }
            | Self::Free { owner, tag, .. } | Self::Close { owner, tag } | Self::ReadFront { owner, tag, .. } => Some((*owner, *tag)),
            Self::Restart { .. } | Self::Watch | Self::Interrupt(_) | Self::Stop => None,
        }
    }
}

struct PoolAt {
    ptr: GpuPtr,
    entries: u32,
    /// The pool it replaces, to be freed when no frame is half submitted.
    old: Option<u32>,
}

enum Done {
    Open { tag: Tag, result: Result<(u32, Opened), i32> },
    Store { tag: Tag, key: Key, bytes: u64, tic: Option<TicEntry>, result: Result<(u32, GpuPtr), i32>, pool: Option<PoolAt> },
    Share { tag: Tag, key: (u32, Id), result: Result<(u32, GpuPtr), i32>, pool: Option<PoolAt> },
    Code { tag: Tag, id: Id, result: Result<[(u32, GpuPtr); 2], i32> },
    Swap { tag: Tag, window: Id, w: u32, h: u32, result: Result<u32, i32> },
    Free { tag: Tag, tic: Option<u32> },
    Closed { tag: Tag },
}

impl Done {
    fn tag(&self) -> Tag {
        match self {
            Done::Open { tag, .. } | Done::Store { tag, .. } | Done::Share { tag, .. } | Done::Code { tag, .. } | Done::Swap { tag, .. } | Done::Free { tag, .. } | Done::Closed { tag } => *tag,
        }
    }
}

enum Sent {
    /// The GPU has it (or it had nothing to draw): answered when its fence completes.
    Submitted,
    /// It stays at the head of the queue, and why: no room, or no target yet.
    Busy(&'static str),
    /// It cannot be drawn: answered in its turn, nothing shown.
    Undrawn,
}

#[derive(Default)]
struct Budget {
    host_bytes: Arc<AtomicU64>,
    host_soft: u64,
    quota: u64,
    vram_bytes: u64,
    superseded_frames: u64,
    slowed_batches: u64,
    last_log: Arc<Mutex<Option<std::time::Instant>>>,
}

impl Budget {
    fn charged(&self) -> u64 {
        self.host_bytes.load(Ordering::Acquire)
    }

    fn release(&self, n: u64) {
        self.host_bytes.fetch_sub(n, Ordering::Release);
    }
}

/// Buffers of uploads that have gone out, for the next ones: an app's frames upload about the same
/// sizes each time. One that nothing had a use for in a second is let go, one of a large picture
/// at once.
#[derive(Default)]
struct Spares {
    /// Smallest first, each with the time it came back.
    list: Vec<(Vec<u8>, u64)>,
}

impl Spares {
    /// A copy of `data`, in the smallest buffer that holds it. One over twice its size stays: an
    /// upload is charged its buffer.
    fn copy(&mut self, data: &[u8]) -> Vec<u8> {
        let at = self.list.partition_point(|(buf, _)| buf.capacity() < data.len());
        if self.list.get(at).is_none_or(|(buf, _)| buf.capacity() > data.len() * 2) { return data.to_vec(); }
        let (mut buf, _) = self.list.remove(at);
        buf.clear();
        buf.extend_from_slice(data);
        buf
    }

    fn give(&mut self, buf: Vec<u8>, now: u64) {
        if buf.capacity() > 4 << 20 { return; }
        let at = self.list.partition_point(|(have, _)| have.capacity() < buf.capacity());
        self.list.insert(at, (buf, now));
    }

    fn trim(&mut self, now: u64) {
        self.list.retain(|(_, since)| now.saturating_sub(*since) < 1_000_000_000);
    }
}

/// What a draw gathers for its constant bank. The session keeps the storage from draw to draw.
#[derive(Default)]
struct DrawScratch {
    handles: Vec<u32>,
    sizes: Vec<[f32; 2]>,
    bank: Vec<u8>,
}

struct Sess {
    budget: Budget,
    draw: DrawScratch,
    spares: Spares,
    /// The last frame's method words and a cut of them, for the next one's.
    words: PushBuf,
    run: PushBuf,
    buffer_uploads: u64,
    borrowed: FastMap<(u32, Id), Borrow>,
    retired: Vec<Tex>,
    zero: Store,    tag: Tag,
    owner: u64,
    opened: Option<Opened>,
    chid: Option<u32>,
    /// The session's channel could not be made: its frames are answered, nothing is drawn.
    dead: Option<i32>,
    tex: FastMap<Id, Tex>,
    buf: FastMap<Id, Buf>,
    pipe: FastMap<Id, Pipe>,
    win: FastMap<Id, Win>,
    cursors: FastMap<Id, cursor::Cursor>,
    /// Jobs not yet with the worker, in order; `issued` counts every job ever put here and
    /// `settled` those answered (the worker answers in order).
    outbox: VecDeque<Job>,
    issued: u64,
    settled: u64,
    /// Frees on their way, and the allocations that wait for them.
    vram: VramWait<Job>,
    /// Each with the jobs that must be answered before it can go.
    queue: VecDeque<(u64, Op)>,
    next_op: u64,
    /// Queue sequence of the latest supersedable frame for each live window.
    unsent: FastMap<Id, u64>,
    cur: Option<Flight>,
    in_flight: VecDeque<InFlight>,
    completions: FrameCompletions,
    staging: StagingRing,
    tic: Pool,
    /// A larger ring from the worker replaces the active one only between frames.
    consts: Option<ConstRing>,
    consts_asked: u64,
    consts_next: Option<ConstRing>,
    completed: u64,
    last_fence: u64,
    fault: Option<u64>,
    frames_done: u64,
    frames_shown: u64,
    flips: u64,
    said_deferred: bool,
    said_vram_wait: bool,
    /// Since when, and at which `frames_done`, work waits; the last look at it; the longest
    /// time between two looks meanwhile; the stall reports made.
    pending_since: Option<(u64, u64)>,
    last_look: u64,
    longest_unseen: u64,
    stalls_said: u32,
    said_display_error: bool,
    /// A flip failed in this look at the display, and when the display is asked again.
    flip_failed: bool,
    flip_retry: FlipRetry,
    /// Its flips kept failing: only a restart of the device brings the display back.
    display_lost: bool,
    next_display_tick: Option<u64>,
    /// First matching completed window waiting for scratch or a display latch.
    pending_handoff: Option<Id>,
    direct_first_frame_ns: Option<u64>,
    /// The causes of skipped out-of-bounds draws already logged (`DrawBoundsCause` bits).
    said_bounds: u8,
}

impl Sess {
    fn new(tag: Tag, owner: u64, host_soft: u64) -> Sess {
        Sess {
            budget: Budget { host_soft, ..Default::default() },
            draw: DrawScratch::default(),
            spares: Spares::default(),
            words: PushBuf::new(),
            run: PushBuf::new(),
            buffer_uploads: 0,
            borrowed: FastMap::default(),
            retired: Vec::new(),
            zero: Store::Queued,
            tag,
            owner,
            opened: None,
            chid: None,
            dead: None,
            tex: FastMap::default(),
            buf: FastMap::default(),
            pipe: FastMap::default(),
            win: FastMap::default(),
            cursors: FastMap::default(),
            outbox: VecDeque::new(),
            issued: 0,
            settled: 0,
            vram: VramWait::default(),
            queue: VecDeque::new(),
            next_op: 0,
            unsent: FastMap::default(),
            cur: None,
            in_flight: VecDeque::new(),
            completions: FrameCompletions::default(),
            staging: StagingRing::default(),
            tic: Pool::default(),
            consts: None,
            consts_asked: 0,
            consts_next: None,
            completed: 0,
            last_fence: 0,
            fault: None,
            frames_done: 0,
            frames_shown: 0,
            flips: 0,
            said_deferred: false,
            said_vram_wait: false,
            pending_since: None,
            last_look: 0,
            longest_unseen: 0,
            stalls_said: 0,
            said_display_error: false,
            flip_failed: false,
            flip_retry: FlipRetry::default(),
            display_lost: false,
            next_display_tick: None,
            pending_handoff: None,
            direct_first_frame_ns: None,
            said_bounds: 0,
        }
    }

    fn issue(&mut self, job: Job) {
        self.issued += 1;
        self.outbox.push_back(job);
    }

    fn read_front(&mut self, worker: &Worker, source: ReadSource) -> Receiver<Option<Pixels>> {
        let (reply, rx) = mpsc::channel();
        // A read replies directly. It shares the owner's FIFO with Free and
        // Close, without adding a dependency to future frame submissions.
        self.outbox.push_back(Job::ReadFront { tag: self.tag, owner: self.owner, source, reply });
        if self.send_jobs(worker) || !self.outbox.is_empty() {
            worker.want(self.tag.0, true, false);
        }
        rx
    }

    fn window_source(&self, s: &Session, window: Id) -> Option<ReadSource> {
        let w = &s.windows.get(s.id, window).ok()?.val;
        if let Some(em) = w.embedded {
            if em.front.is_none() { return None }
            let tex = self.tex.get(&em.front).filter(|t| t.source.window && !t.retiring)?;
            let mut state = lock(&tex.source.state);
            return Some(ReadSource::Embedded {
                handle: tex.store.handle()?.into(), w: tex.source.w, h: tex.source.h,
                fence: state.fence, _pin: state.used.capture()?,
            });
        }
        if s.parent != HOST { return None }
        Some(ReadSource::Swap(self.win.get(&window)?.swap.handle()?.into()))
    }

    fn push(&mut self, op: Op) {
        if let Op::Frame(new) = &op {
            // World promotes a completed child slot to the parent's front.
            // Every such completion must correspond to an actual draw.
            if new.window && new.lent.is_none() {
                let first = self.next_op - self.queue.len() as u64;
                let old = self.unsent.remove(&new.target).and_then(|n| n.checked_sub(first));
                if let Some(i) = old.filter(|i| *i != 0 || self.cur.is_none()) {
                    let older = &mut self.queue[i as usize].1;
                    if let Op::Frame(f) = older {
                        let undrawn = Op::Undrawn { target: f.target, kind: f.kind, frame: f.frame };
                        self.budget.release(older.host_bytes() - undrawn.host_bytes());
                        *older = undrawn;
                        self.budget.superseded_frames += 1;
                    }
                }
                if new.passes.iter().all(|p| p.color.iter().all(Id::is_none) && p.depth.is_none()) {
                    self.unsent.insert(new.target, self.next_op);
                }
            }
        }
        if let Op::Drop(Dst::Win(id)) = &op { self.unsent.remove(id); }
        self.next_op += 1;
        self.budget.host_bytes.fetch_add(op.host_bytes(), Ordering::Release);
        self.queue.push_back((self.issued, op));
    }

    fn free(&mut self, handles: Vec<u32>, swaps: Vec<u32>, tic: Option<u32>) {
        let (tag, owner) = (self.tag, self.owner);
        self.vram.freeing();
        self.issue(Job::Free { tag, owner, handles, swaps, tic });
    }

    /// What `job` was to allocate, as it stands. None once that is gone or has another size.
    fn asked(&self, job: &Job) -> Option<Store> {
        match *job {
            Job::Store { key: Key::Zero, .. } => Some(self.zero),
            Job::Store { key: Key::Tex(id), .. } => self.tex.get(&id).map(|t| t.store),
            Job::Store { key: Key::Buf(id), .. } => self.buf.get(&id).map(|b| b.store),
            Job::Store { key: Key::Consts(cap), .. } => (self.consts_asked == cap).then_some(Store::Queued),
            Job::Store { key: Key::ScreenScratch(id, w, h), .. } => self.win.get(&id).filter(|win| (win.w, win.h) == (w, h)).and_then(|win| win.screen_scratch),
            Job::Swap { window, w, h, .. } => self.win.get(&window).filter(|win| (win.w, win.h) == (w, h)).map(|win| win.swap),
            _ => None,
        }
    }

    /// Whether `job` is to be asked again. One that failed is, unless what was uploaded
    /// meanwhile is lost: its next frame draws the rest anew.
    fn awaits(&self, job: &Job) -> bool {
        match self.asked(job) {
            Some(Store::Queued) => true,
            Some(Store::Failed) => match *job {
                Job::Store { key: Key::Buf(_), .. } => false,
                Job::Store { key: Key::Tex(id), .. } => self.tex.get(&id).is_some_and(|t| lock(&t.source.state).recorded == 0),
                _ => true,
            },
            _ => false,
        }
    }

    /// `job` was refused VRAM and is asked again at the session's next free. True when one is
    /// on its way: what it allocates waits for it. Otherwise that has failed until then.
    fn waits_for_vram(&mut self, what: &str, bytes: u64, job: Job) -> bool {
        let first = matches!(self.asked(&job), Some(Store::Queued));
        let waits = self.vram.refused(job);
        if waits && !self.said_vram_wait {
            self.said_vram_wait = true;
            println!("[hal-nv] session {}: an allocation waits for the VRAM its frees give back (said once)", self.tag.0);
        } else if first && !waits {
            println!("[hal-nv] session {}: no VRAM for {what}: {} KiB asked, {} of {} MiB used; it is asked again at the next free", self.tag.0, bytes >> 10, self.budget.vram_bytes >> 20, self.budget.quota >> 20);
        }
        waits && first
    }

    /// Hands the worker its jobs, in order. A job that frees waits while a frame is half
    /// submitted: the rest of that frame may still name what it frees. True when the worker's
    /// queue was full.
    fn send_jobs(&mut self, worker: &Worker) -> bool {
        while let Some(job) = self.outbox.pop_front() {
            if matches!(job, Job::Free { .. }) && self.cur.is_some() {
                self.outbox.push_front(job);
                return false;
            }
            match worker.jobs.try_send(job) {
                Ok(()) => {
                    JOBS_SENT.fetch_add(1, Ordering::Relaxed);
                }
                Err(TrySendError::Full(job)) => {
                    self.outbox.push_front(job);
                    return true;
                }
                // The worker is gone (the process ends): nothing answers any more.
                Err(TrySendError::Disconnected(_)) => return false,
            }
        }
        false
    }

    fn answer(&mut self, st: &GpuBridgeState, world: &mut World, f: &InFlight, now: u64) {
        let sid = self.tag.0;
        let running = self.fault.is_none() && self.dead.is_none();
        if let Some(win) = f.swap.filter(|_| running).and_then(|swap| {
            self.win.get_mut(&f.target).filter(|win| win.swap.handle() == Some(swap))
        }) {
            win.presented = win.presented.wrapping_add(1);
            if !st.native_display() && BOOT_SPLASH_SESSION.load(Ordering::Acquire) == 0 {
                #[cfg(feature = "cpu-gop")]
                let firmware = nv_bridge::cpu_gop_active();
                #[cfg(not(feature = "cpu-gop"))]
                let firmware = false;
                if !firmware {
                    remote_input::present_desktop(world, sid, f.target, win.w, win.h);
                }
                if sid != HOST && ON_APP_FIRST_FRAME_ARMED.swap(false, Ordering::AcqRel) {
                    self.direct_first_frame_ns = Some(now);
                }
            }
            world.window_presented(sid, f.target, f.frame, 0, now);
            self.frames_shown += 1;
            if WATCH_SESSION.load(Ordering::Acquire) == u64::from(sid) && WATCH_FENCE.load(Ordering::Acquire) == f.fence {
                WATCH_ANSWERED.store(1, Ordering::Release);
            }
        } else if f.lent && running {
            world.window_presented(sid, f.target, f.frame, 0, now);
            self.frames_shown += 1;
        }
        self.frame_done(world, f, now);
    }

    fn frame_done(&mut self, world: &mut World, f: &InFlight, now: u64) {
        world.frame_done(self.tag.0, f.target, f.kind, f.frame, 0, now, [0.0; 2]);
        self.frames_done += 1;
    }

    /// Answers everything the session still asks of a lost device. Nothing of it is drawn, and
    /// none of its jobs goes to the worker any more.
    fn abandon(&mut self, world: &mut World, now: u64) {
        self.dead.get_or_insert(-ENODEV);
        self.outbox.clear();
        self.unsent.clear();
        self.cur = None;
        self.next_display_tick = None;
        self.pending_handoff = None;
        for (_, op) in std::mem::take(&mut self.queue) {
            self.budget.release(op.host_bytes());
            self.in_flight.extend(op.undrawn());
        }
        for f in std::mem::take(&mut self.in_flight) {
            self.frame_done(world, &f, now);
        }
        self.completions.fail("NVIDIA GPU lost");
    }

    fn screen_handoff(st: &GpuBridgeState, s: &Session) -> Option<(ScreenHandoff, (u32, u32, SurfaceFormat))> {
        if st.output_changing() { return None }
        let boot = BOOT_SPLASH_SESSION.load(Ordering::Acquire);
        let owner = st.screen_window_owner();
        let handoff = ScreenHandoff::candidate(s, boot, st.native_display(), owner.is_some())?;
        if owner.is_some_and(|cur| cur != owner_of(boot)) { return None }
        Some((handoff, st.screen_mode()?))
    }

    fn answer_completed(&mut self, st: &GpuBridgeState, world: &mut World, now: u64) {
        let stopped = self.fault.is_some() || self.dead.is_some();
        while self.in_flight.front().is_some_and(|f| stopped || f.fence <= self.completed) {
            let f = self.in_flight.pop_front().unwrap();
            self.answer(st, world, &f, now);
        }
    }

    fn ensure_screen_scratches(&mut self, st: &GpuBridgeState, world: &World) {
        if self.dead.is_some() || self.fault.is_some() { return }
        let Some(s) = world.session(self.tag.0) else { return };
        let Some((handoff, (mw, mh, fmt))) = Self::screen_handoff(st, s) else { return };
        let bytes = Surface3d::blocklinear_bytes(mw, mh, fmt);
        let mut to_alloc = Vec::new();
        for (&win_id, w) in &mut self.win {
            if w.screen_scratch.is_none() && handoff.matches(s, win_id, (w.w, w.h), (mw, mh)) {
                w.screen_scratch = Some(Store::Queued);
                to_alloc.push(win_id);
            }
        }
        let (tag, owner) = (self.tag, self.owner);
        for win_id in to_alloc {
            self.issue(Job::Store {
                tag,
                owner,
                key: Key::ScreenScratch(win_id, mw, mh),
                bytes,
                tic: None,
            });
        }
    }

    fn display_error(&mut self, st: &GpuBridgeState, error: makepad_os_nv::NvError) {
        if !self.said_display_error {
            self.said_display_error = true;
            println!("[hal-nv] session {}: direct window flip: {error}", self.tag.0);
        }
        self.flip_failed |= st.native_display();
    }

    /// Plans the next try of a flip that failed, or gives the display up after the last one.
    fn settle_flips(&mut self, now: u64) {
        if !std::mem::take(&mut self.flip_failed) || self.dead.is_some() || self.fault.is_some() { return }
        if self.flip_retry.failed(now) { return }
        println!("[hal-nv] session {}: its flips keep failing, the display is lost", self.tag.0);
        self.display_lost = true;
        self.dead = Some(-ENODEV);
        self.pending_handoff = None;
        self.invalidate_textures();
        remote_input::closed(self.tag.0, None);
    }

    /// The whole device is lost with this session, not only the session's own channel.
    fn lost_device(&self) -> bool {
        self.fault.is_some() || self.display_lost
    }

    fn try_screen_handoff(&mut self, st: &mut GpuBridgeState, world: &World, now: u64) -> Option<(u32, u64)> {
        if self.fault.is_some() || self.dead.is_some() {
            self.pending_handoff = None;
            return None;
        }
        if self.flip_failed || !self.flip_retry.may_try(now) { return None }
        let s = world.session(self.tag.0)?;
        let Some((handoff, (mw, mh, _))) = Self::screen_handoff(st, s) else {
            self.pending_handoff = None;
            return None;
        };
        let win_id = if handoff == ScreenHandoff::Splash {
            self.win.iter().find_map(|(&id, w)| {
                (w.swap.handle().is_some() && w.screen_scratch.and_then(|a| a.handle()).is_some()
                    && (w.w, w.h) == (mw, mh)).then_some(id)
            })?
        } else {
            let shown = self.win.iter().filter(|(_, w)| w.presented != 0).map(|(&id, w)| (id, (w.w, w.h)));
            self.pending_handoff = handoff.asking(s, (mw, mh), self.pending_handoff, shown);
            self.pending_handoff?
        };
        let w = self.win.get(&win_id)?;
        let swap = w.swap.handle()?;
        let scratch = match w.screen_scratch? {
            // One that was refused VRAM is asked again at the next free.
            Store::Queued | Store::Failed => return None,
            Store::Ready { handle, .. } => handle,
        };
        let initial = (handoff != ScreenHandoff::Splash || w.presented != 0).then_some((swap, self.completed));
        let result = st.handoff_screen_window(st.screen_window_owner(), self.owner, win_id, initial, scratch, st.screen_beat_ns());
        // Selection installs the window before polling its first flip. Even a
        // failed poll can leave the scratch and display readers with the bridge.
        if st.screen_window_owner() == Some(self.owner) {
            self.win.get_mut(&win_id).unwrap().screen_scratch = None;
            self.pending_handoff = None;
        }
        match result {
            Err(error) => {
                self.display_error(st, error);
                // A window that was selected all the same only has its first flip to repeat.
                if !st.native_display() || st.screen_window_owner() != Some(self.owner) { return None }
            }
            Ok(false) => return None,
            Ok(true) => {}
        }
        if st.native_display() {
            self.cursor_selected(win_id);
            remote_input::present_desktop(world, self.tag.0, win_id, mw, mh);
        }
        handoff.finish(&BOOT_SPLASH_SESSION, &ON_APP_FIRST_FRAME_ARMED).map(|sid| (sid, now))
    }

    fn poll_channel(&mut self, st: &mut GpuBridgeState) {
        let was_running = self.dead.is_none() && self.fault.is_none();
        if let Some((done, fault)) = st.hal_poll(self.owner) {
            self.completed = done;
            self.tic.reclaim(done);
            if self.fault.is_none() && fault.is_some() {
                self.fault = fault;
                let queue = if st.shared_graphics_queue() { "the GPU queue of all sessions" } else { "its channel" };
                println!("[hal-nv] session {}: {queue} stopped on a GPU fault; its frames are answered and not shown", self.tag.0);
            }
        } else if self.opened.is_some() {
            self.dead = Some(-ENODEV);
        }
        if was_running && (self.dead.is_some() || self.fault.is_some()) {
            self.invalidate_textures();
        }
    }

    fn invalidate_textures(&self) {
        for tex in self.tex.values().chain(&self.retired) {
            lock(&tex.source.state).store = Store::Failed;
        }
    }

    /// One look at the session's GPU and as much of its queue as goes without waiting. Returns
    /// `(want_again, handoff_completed)` where `handoff_completed` is `Some((boot_sid, now))`
    /// on the first app frame. A nonzero `boot_sid` also needs waking after transfer.
    fn advance(&mut self, st: &mut GpuBridgeState, world: &mut World, now: u64) -> (bool, Option<(u32, u64)>) {
        // Release a latched surface before retrying a queued frame. The display's
        // release semaphore may be the last event until that frame reaches the GPU.
        if self.flip_retry.may_try(now) && self.dead.is_none() && !st.output_changing() {
            if let Err(error) = st.advance_hal_scanout(self.owner) {
                self.display_error(st, error);
            }
        }
        self.poll_channel(st);
        self.ensure_screen_scratches(st, world);
        self.answer_completed(st, world, now);
        let mut handoff = self.try_screen_handoff(st, world, now).or_else(|| self.direct_first_frame_ns.take().map(|ns| (0, ns)));
        let mut busy = None;
        while let Some((needs, op)) = self.queue.pop_front() {
            if needs > self.settled {
                // The worker's answer wakes the session.
                self.queue.push_front((needs, op));
                break;
            }
            let charge = op.host_bytes();
            if self.fault.is_some() || self.dead.is_some() {
                st.end_frame(self.owner);
                if let Some((_, surface)) = self.cur.take().and_then(|cur| cur.back) { st.swap_cancel(self.owner, surface); }
                self.in_flight.extend(op.undrawn());
                match op {
                    // What it held goes with the session.
                    Op::Drop(dst) => self.forget(dst),
                    Op::Unshare(key) => self.unshare(key),
                    Op::Frame(_) | Op::Undrawn { .. } | Op::Cursor(_) | Op::Completion | Op::Upload { .. } | Op::UploadRect { .. } => {}
                }
                self.budget.release(charge);
                continue;
            }
            match op {
                Op::Completion => self.completions.submitted(self.last_fence),
                Op::Cursor(mut capture) => match self.capture_cursor(st, &mut capture) {
                    Ok(false) => {
                        self.queue.push_front((needs, Op::Cursor(capture)));
                        busy = Some("cursor texture copy pending");
                        break;
                    }
                    Err(error) => println!("[hal-nv] cursor texture unavailable ({error})"),
                    Ok(true) => {}
                },
                Op::Upload { dst, at, bytes, mut sent } => {
                    match self.upload(st, dst, at, &bytes, &mut sent) {
                        Ok(None) => {
                            self.queue.push_front((needs, Op::Upload { dst, at, bytes, sent }));
                            busy = Some("its channel or its staging buffer has no room for an upload yet");
                            break;
                        }
                        Ok(Some(count)) => {
                            self.buffer_uploads += count as u64;
                            for _ in 1..count {
                                let (_, Op::Upload { bytes, .. }) = self.queue.pop_front().unwrap() else { unreachable!() };
                                self.budget.release(bytes.capacity() as u64);
                                self.spares.give(bytes, now);
                            }
                        }
                        Err(errno) => println!("[hal-nv] session {}: an upload of {} bytes was refused ({errno})", self.tag.0, bytes.len()),
                    }
                    self.spares.give(bytes, now);
                }
                Op::UploadRect { dst, x, y, row_bytes, rows, bytes, mut sent_rows, update } => {
                    match self.upload_rect(st, dst, x, y, row_bytes, rows, &bytes, &mut sent_rows) {
                        Ok(false) => {
                            self.queue.push_front((needs, Op::UploadRect { dst, x, y, row_bytes, rows, bytes, sent_rows, update }));
                            busy = Some("the staging ring or the channel is busy");
                            break;
                        }
                        result => if let Some(t) = self.tex.get(&dst) {
                            let mut state = lock(&t.source.state);
                            if let Err(errno) = result {
                                state.store = Store::Failed;
                                println!("[hal-nv] session {}: rectangle upload failed ({errno})", self.tag.0);
                            } else if x == 0 && y == 0 && rows == t.source.h && row_bytes == t.source.w * t.source.format.bytes_per_texel() {
                                state.store = t.store;
                            }
                            state.submitted = update;
                            state.fence = self.last_fence;
                        },
                    }
                    self.spares.give(bytes, now);
                }
                Op::Undrawn { target, kind, frame } => {
                    self.in_flight.push_back(InFlight { target, kind, frame, fence: self.last_fence, swap: None, lent: false });
                }
                Op::Unshare(key) => self.unshare(key),
                Op::Frame(mut rec) => match self.submit_frame(st, &mut rec) {
                    Sent::Submitted => {}
                    Sent::Undrawn => {
                        self.cur = None;
                        self.frame_handed(&rec, self.last_fence);
                        self.in_flight.push_back(InFlight { target: rec.target, kind: rec.kind, frame: rec.frame, fence: self.last_fence, swap: None, lent: false });
                    }
                    Sent::Busy(why) => {
                        self.queue.push_front((needs, Op::Frame(rec)));
                        busy = Some(why);
                        break;
                    }
                },
                Op::Drop(dst) => {
                    let (mut handles, mut swaps, mut tic) = (Vec::new(), Vec::new(), None);
                    match dst {
                        Dst::Tex(id) => {
                            if let Some(t) = self.tex.remove(&id) {
                                if Arc::strong_count(&t.source) > 1 {
                                    if matches!(t.store, Store::Queued) {
                                        // It still waited for VRAM: its readers have nothing to sample.
                                        lock(&t.source.state).store = Store::Failed;
                                    }
                                    self.retired.push(t);
                                    continue;
                                }
                                handles.extend(t.store.handle());
                                tic = t.tic;
                            }
                        }
                        Dst::Buf(id) => handles.extend(self.buf.remove(&id).and_then(|b| b.store.handle())),
                        Dst::Pipe(id) => {
                            if let Some(p) = self.pipe.remove(&id) {
                                handles.extend(p.code.iter().filter_map(Store::handle));
                            }
                        }
                        Dst::Win(id) => {
                            self.cursor_closed(st, id);
                            if let Some(w) = self.win.remove(&id) {
                                handles.extend(w.screen_scratch.and_then(|s| s.handle()));
                                swaps.extend(w.swap.handle());
                                swaps.extend(w.old);
                            }
                            if self.pending_handoff == Some(id) {
                                self.pending_handoff = None;
                            }
                        }
                    }
                    if !handles.is_empty() || !swaps.is_empty() {
                        self.free(handles, swaps, tic);
                    } else if let Some(index) = tic {
                        self.tic.give(index);
                    }
                }
            }
            self.budget.release(charge);
        }
        self.spares.trim(now);
        let mut i = 0;
        while i < self.retired.len() {
            if Arc::strong_count(&self.retired[i].source) == 1 {
                let t = self.retired.swap_remove(i);
                self.free(t.store.handle().into_iter().collect(), Vec::new(), t.tic);
            } else {
                i += 1;
            }
        }
        if let Some((quota, used)) = st.hal_budget(self.owner) {
            self.budget.quota = quota;
            self.budget.vram_bytes = used;
        }
        self.poll_channel(st);
        self.answer_completed(st, world, now);
        if handoff.is_none() {
            handoff = self.try_screen_handoff(st, world, now).or_else(|| self.direct_first_frame_ns.take().map(|ns| (0, ns)));
        }
        let cursor_busy = self.dead.is_none() && self.fault.is_none() && !self.submit_cursor(st);
        self.flips = st.hal_flips(self.owner);
        if let Some(why) = busy {
            DEFERRED.fetch_add(1, Ordering::Relaxed);
            if !self.said_deferred {
                self.said_deferred = true;
                let diag = st.hal_debug_state(self.owner).unwrap_or_default();
                println!(
                    "[hal-nv] session {}: {why}; {} operations stay queued until its GPU has moved (said once) [stage={}/{} done={} {diag}]",
                    self.tag.0, self.queue.len(), self.staging.used, self.staging.fence, self.completed
                );
            }
        }
        self.settle_flips(now);
        // Subscribe to latch interrupts even when the last render already
        // completed. Retain a deadline for a failed latch or a virtual output.
        self.next_display_tick = if self.dead.is_some() {
            None
        } else {
            st.window_scanout_interval(self.owner)
                .or_else(|| (cursor_busy || self.pending_handoff.is_some()).then(|| st.screen_beat_ns()))
                .map(|interval| now.saturating_add(interval))
                .into_iter().chain(self.flip_retry.due()).min()
        };
        let want = self.next_display_tick.is_some()
            || busy.is_some()
            || !self.in_flight.is_empty()
            || !self.retired.is_empty();
        self.report_stall(st, now, busy, want);
        (want, handoff)
    }

    /// A line for work that did not move for half a second: what it waited for, and whether
    /// anything looked at it meanwhile.
    fn report_stall(&mut self, st: &GpuBridgeState, now: u64, busy: Option<&'static str>, want: bool) {
        self.longest_unseen = self.longest_unseen.max(now.saturating_sub(self.last_look));
        self.last_look = now;
        let waited = self.pending_since.map_or(0, |(since, _)| now.saturating_sub(since));
        let stalled = waited >= STALL_NS;
        if stalled && self.stalls_said < STALL_LINES {
            self.stalls_said += 1;
            let head = self.queue.front().map(|(needs, op)| (*needs, match op {
                Op::Upload { .. } | Op::UploadRect { .. } => "upload",
                Op::Frame(_) => "frame",
                Op::Undrawn { .. } => "undrawn",
                Op::Completion => "completion",
                Op::Cursor(_) => "cursor",
                Op::Unshare(_) => "unshare",
                Op::Drop(_) => "drop",
            }));
            println!(
                "[hal-nv] session {}: no frame for {} ms, unseen {} ms at most: queue {} head {head:?} settled {} outbox {} busy {busy:?} want {want} | in flight {} (first fence {:?}) done {} last {} | flips {} interval {:?} handoff {} screen {:?} changing {} | waits {} jobs {}/{} | {}",
                self.tag.0, waited / 1_000_000, self.longest_unseen / 1_000_000,
                self.queue.len(), self.settled, self.outbox.len(),
                self.in_flight.len(), self.in_flight.front().map(|f| f.fence), self.completed, self.last_fence,
                self.flips, st.window_scanout_interval(self.owner),
                self.pending_handoff.is_some(), st.screen_mode().map(|(w, h, _)| (w, h)), st.output_changing(),
                WORKER_WAITS.load(Ordering::Relaxed), JOBS_DONE.load(Ordering::Relaxed), JOBS_SENT.load(Ordering::Relaxed),
                st.hal_debug_state(self.owner).unwrap_or_default()
            );
        }
        if self.in_flight.is_empty() && self.queue.is_empty() {
            (self.pending_since, self.longest_unseen) = (None, 0);
        } else if stalled || self.pending_since.is_none_or(|(_, done)| done != self.frames_done) {
            (self.pending_since, self.longest_unseen) = (Some((now, self.frames_done)), 0);
        }
    }

    fn unshare(&mut self, key: (u32, Id)) {
        if let Some(b) = self.borrowed.remove(&key) {
            if let Some(handle) = b.store.handle() {
                self.issue(Job::Unshare { tag: self.tag, owner: self.owner, handle, tic: b.tic });
            } else if let Some(index) = b.tic {
                self.tic.give(index);
            }
        }
    }

    fn forget(&mut self, dst: Dst) {
        match dst {
            Dst::Tex(id) => drop(self.tex.remove(&id)),
            Dst::Buf(id) => drop(self.buf.remove(&id)),
            Dst::Pipe(id) => drop(self.pipe.remove(&id)),
            Dst::Win(id) => drop(self.win.remove(&id)),
        }
    }

    /// Where `n` bytes go in the staging buffer; None while the GPU still reads what fills it.
    fn room(&mut self, st: &mut GpuBridgeState, n: usize) -> Option<usize> {
        if let Some(at) = self.staging.room(n, self.completed) { return Some(at) }
        self.completed = st.hal_poll(self.owner)?.0;
        self.staging.room(n, self.completed)
    }

    /// Copies `bytes[*sent..]` to `dst` through the staging buffer, on the session's own
    /// channel. `Ok(false)`: no room yet, `sent` says how far it got.
    fn stage_to(&mut self, st: &mut GpuBridgeState, dst: GpuPtr, bytes: &[u8], sent: &mut usize, wait_gr: bool) -> Result<bool, i32> {
        if *sent == bytes.len() { return Ok(true) }
        let staging = self.opened.map(|o| o.staging).ok_or(-ENODEV)?;
        while *sent < bytes.len() {
            let n = (bytes.len() - *sent).min(STAGING_BYTES);
            let Some(at) = self.room(st, n) else { return Ok(false) };
            st.hal_stage(staging, at, &bytes[*sent..*sent + n])?;
            let copy = (at as u64, GpuPtr(dst.0 + *sent as u64), n as u64);
            if !self.submit_uploads(st, staging, &[copy], wait_gr)? { return Ok(false) }
            *sent += n;
        }
        Ok(true)
    }

    fn submit_uploads(&mut self, st: &mut GpuBridgeState, staging: PinnedId, copies: &[(u64, GpuPtr, u64)], wait_gr: bool) -> Result<bool, i32> {
        let Some(fence) = st.hal_upload(self.owner, staging, copies, wait_gr)? else { return Ok(false) };
        let &(offset, _, bytes) = copies.last().unwrap();
        self.staging.commit(copies[0].0 as usize, (offset + bytes) as usize, fence);
        self.last_fence = self.last_fence.max(fence);
        Ok(true)
    }

    /// Stage a run of ready buffer updates together. The queue retains every
    /// byte until the device accepts the whole run. None means retry later.
    fn upload(&mut self, st: &mut GpuBridgeState, dst: Id, at: u64, bytes: &[u8], sent: &mut usize) -> Result<Option<usize>, i32> {
        let Some(ptr) = self.buf.get(&dst).and_then(|b| b.store.ptr()) else { return Ok(Some(0)) };
        let dst = GpuPtr(ptr.0 + at);
        if *sent != 0 || bytes.len() >= STAGING_BYTES || !matches!(self.queue.front(), Some((_, Op::Upload { .. }))) {
            return Ok(self.stage_to(st, dst, bytes, sent, true)?.then_some(1));
        }
        let staging = self.opened.ok_or(-ENODEV)?.staging;
        let Some(start) = self.room(st, bytes.len()) else { return Ok(None) };
        st.hal_stage(staging, start, bytes)?;
        let mut copies = [(0, GpuPtr(0), 0); UPLOAD_BATCH];
        copies[0] = (start as u64, dst, bytes.len() as u64);
        let mut count = 1;
        let mut end = start + bytes.len();
        for (needs, op) in self.queue.iter().take(UPLOAD_BATCH - 1) {
            let Op::Upload { dst, at, bytes, sent: 0 } = op else { break };
            let pos = end.next_multiple_of(STAGE_ALIGN);
            if *needs > self.settled || pos + bytes.len() > self.staging.limit(start) { break }
            let Some(ptr) = self.buf.get(dst).and_then(|b| b.store.ptr()) else { break };
            if st.hal_stage(staging, pos, bytes).is_err() { break }
            copies[count] = (pos as u64, GpuPtr(ptr.0 + at), bytes.len() as u64);
            count += 1;
            end = pos + bytes.len();
        }
        Ok(self.submit_uploads(st, staging, &copies[..count], true)?.then_some(count))
    }

    fn upload_rect(&mut self, st: &mut GpuBridgeState, id: Id, x: u32, y: u32, row: u32, rows: u32, bytes: &[u8], sent: &mut u32) -> Result<bool, i32> {
        let Some(t) = self.tex.get(&id) else { return Err(-ENODEV) };
        let image = t.surface().ok_or(-ENODEV)?;
        let staging = self.opened.ok_or(-ENODEV)?.staging;
        let per_band = STAGING_BYTES / row as usize;
        while *sent < rows {
            let count = (rows - *sent).min(per_band as u32);
            let start = *sent as usize * row as usize;
            let size = count as usize * row as usize;
            let Some(at) = self.room(st, size) else { return Ok(false) };
            st.hal_stage(staging, at, &bytes[start..start + size])?;
            let rect = [x, y + *sent, row, count];
            let Some(fence) = st.hal_upload_rect(self.owner, staging, at, &image, rect)? else { return Ok(false) };
            self.staging.commit(at, at + size, fence);
            self.last_fence = self.last_fence.max(fence);
            *sent += count;
        }
        Ok(true)
    }

    fn prepare_borrows(&mut self, st: &mut GpuBridgeState, rec: &mut FrameRec) -> bool {
        for sample in &mut rec.borrows {
            sample.ready = false;
            let key = sample.key;
            let Some(b) = self.borrowed.get_mut(&key) else { continue };
            let state = lock(&b.source.state);
            let failed = matches!(b.store, Store::Failed);
            if matches!(state.store, Store::Failed) || (failed && sample.tried) { continue }
            let from = owner_of(key.0);
            let Some((done, fault)) = st.hal_poll(from) else {
                if !failed && matches!(state.store, Store::Queued) { return false }
                continue;
            };
            if fault.is_some() { continue }
            // A child's window is sampled as its GPU last finished it: its parent never waits
            // for frames the child has not handed over.
            let behind = !b.source.window && state.submitted < sample.update;
            if behind || (!(b.source.window && st.shared_graphics_queue()) && (state.used.drawing() || state.fence > done)) {
                if failed { continue }
                return false;
            }
            if matches!(b.store, Store::Ready { .. }) {
                sample.ready = true;
                continue;
            }
            if matches!(b.store, Store::Queued) && b.attempt.is_some() {
                sample.tried = true;
                return false;
            }
            let Some(handle) = state.store.handle() else { return false };
            let Some((quota, used)) = st.hal_budget(self.owner) else { continue };
            let available = quota.saturating_sub(used);
            if b.attempt.is_some_and(|(version, room)| version == state.submitted && available <= room) {
                continue;
            }
            let Some(index) = b.tic else { continue };
            let tic = TicEntry { index, w: b.source.w, h: b.source.h, format: b.source.format };
            // A continually updating atlas cannot keep retrying a failed mapping
            // ahead of this frame's other draws.
            sample.tried = true;
            b.attempt = Some((state.submitted, available));
            b.store = Store::Queued;
            drop(state);
            self.issue(Job::Share { tag: self.tag, owner: self.owner, from, handle, key, tic });
            return false;
        }
        true
    }

    /// The children's windows this frame samples wait with their next frames until `fence` of
    /// this session (None: while the frame is being handed over).
    fn mark_reads(&self, rec: &FrameRec, fence: Option<u64>) {
        for b in rec.borrows.iter().filter(|b| b.ready) {
            if let Some(source) = self.borrowed.get(&b.key).map(|b| &b.source).filter(|s| s.window) {
                lock(&source.state).used.read(self.owner, fence);
            }
        }
    }

    /// The frame went to the GPU, or was given up, `fence` its last: the child's window it drew
    /// can be sampled once that completes, the ones it sampled can be drawn again.
    fn frame_handed(&self, rec: &FrameRec, fence: u64) {
        if let Some(t) = rec.lent.and_then(|tex| self.tex.get(&tex)) {
            let mut state = lock(&t.source.state);
            state.used.drawn();
            state.fence = state.fence.max(fence);
        }
        self.mark_reads(rec, Some(fence));
    }

    fn submit_frame(&mut self, st: &mut GpuBridgeState, rec: &mut FrameRec) -> Sent {
        if self.cur.is_none() {
            if !self.prepare_borrows(st, rec) {
                return Sent::Busy("its atlas upload or read-only mapping is pending");
            }
            if let Some(next) = self.consts_next.take() {
                if let Some(old) = self.consts.replace(next) {
                    self.free(vec![old.handle], Vec::new(), None);
                }
            }
            let (consts_slot, consts_at) = if rec.consts.is_empty() {
                (None, GpuPtr(0))
            } else {
                let Some(ring) = self.consts.as_ref().filter(|r| rec.consts.len() as u64 <= r.stride) else { return Sent::Undrawn };
                let Some((i, ptr)) = ring.available(self.completed) else {
                    return Sent::Busy("all constant banks are still in use");
                };
                (Some(i), ptr)
            };
            let (mut back, mut lent) = (None, None);
            if let Some(tex) = rec.lent {
                let Some(t) = self.tex.get(&tex) else { return Sent::Undrawn };
                match t.store {
                    Store::Queued => return Sent::Busy("its window's texture is being made"),
                    Store::Failed => return Sent::Undrawn,
                    Store::Ready { .. } => {}
                }
                if !t.source.reads_done(st) {
                    return Sent::Busy("its window's last frame is still being read");
                }
                let Some(surface) = t.surface() else { return Sent::Undrawn };
                lock(&t.source.state).used.draw();
                lent = Some(surface);
            } else if rec.window {
                // A contended bridge can defer scratch allocation until after
                // this frame was queued. Keep its first front ready for selection.
                match self.win.get(&rec.target).map(|w| (w.swap, w.screen_scratch)) {
                    Some((_, Some(Store::Queued))) => return Sent::Busy("its screen scratch is being made"),
                    Some((Store::Ready { handle, .. }, _)) => match st.acquire_window_target(self.owner, rec.target, handle) {
                        Ok(Some(surface)) => back = Some((handle, surface)),
                        Ok(None) => return Sent::Busy("its window is still rendering or all its back buffers are held"),
                        Err(_) => return Sent::Undrawn,
                    },
                    Some((Store::Queued, _)) => return Sent::Busy("its window's swap chain is being made"),
                    Some((Store::Failed, _)) | None => return Sent::Undrawn,
                }
            }
            self.mark_reads(rec, None);
            self.cur = Some(Flight { back, lent, consts_at, consts_slot, consts_sent: 0, words: None, cuts: Vec::new(), next: 0, fence: 0 });
        }
        let Some(mut cur) = self.cur.take() else { return Sent::Undrawn };
        let result = if cur.back.is_some_and(|(swap, s)| !st.window_target_active(self.owner, swap, s)) {
            Sent::Undrawn
        } else {
            self.submit_frame_methods(st, rec, &mut cur)
        };
        if matches!(result, Sent::Busy(_)) {
            self.cur = Some(cur);
            return result;
        }
        st.end_frame(self.owner);
        // A busy frame retains exclusive use of its slot in self.cur. Even
        // an abandoned frame may have published an upload or some draw cuts.
        if let (Some(i), Some(ring)) = (cur.consts_slot, &mut self.consts) {
            ring.fences[i] = cur.fence.max(if cur.consts_sent == 0 { 0 } else { self.staging.fence });
            ring.next = (i + 1) % SWAP_BUFS;
        }
        if let Some((_, surface)) = cur.back {
            // Commit consumes a scratch acquire. All other exits cancel it, including
            // empty draws and failed encodes after a partial submission.
            st.swap_cancel(self.owner, surface);
        }
        if let Some(words) = cur.words { self.words = words; }
        result
    }

    fn submit_frame_methods(&mut self, st: &mut GpuBridgeState, rec: &FrameRec, cur: &mut Flight) -> Sent {
        // ConstRing::available checked the last GR reader. Flight retains
        // this slot exclusively across partial uploads and Busy retries.
        match self.stage_to(st, cur.consts_at, &rec.consts, &mut cur.consts_sent, false) {
            Ok(true) => {}
            Ok(false) => {
                return Sent::Busy("its channel or its staging buffer has no room for a frame's constants yet");
            }
            Err(_) => return Sent::Undrawn,
        }
        if cur.words.is_none() {
            let target = cur.back.map(|(_, surface)| surface).or(cur.lent);
            let mut pb = std::mem::take(&mut self.words);
            pb.words.clear();
            self.encode(rec, target.as_ref(), cur.consts_at, &mut pb);
            let words = cur.words.insert(pb);
            let Ok(max) = st.hal_submit_words(self.owner) else { return Sent::Undrawn };
            let Ok(runs) = split_methods(&words.words, max) else { return Sent::Undrawn };
            let mut at = 0;
            cur.cuts.extend(runs.iter().map(|run| { at += run.len(); at }));
        }
        while let (Some(&end), Some(words)) = (cur.cuts.get(cur.next), cur.words.as_ref()) {
            // Nearly every frame is one submission: its words go as they are.
            let run = if cur.cuts.len() == 1 { words } else {
                let start = cur.next.checked_sub(1).map_or(0, |last| cur.cuts[last]);
                self.run.words.clear();
                self.run.words.extend_from_slice(&words.words[start..end]);
                &self.run
            };
            match st.hal_submit(self.owner, run, cur.next + 1 < cur.cuts.len()) {
                Ok(Some(fence)) => {
                    cur.fence = fence;
                    // A later cut can be refused after this one reached the GPU.
                    self.last_fence = self.last_fence.max(fence);
                    cur.next += 1;
                }
                Ok(None) => {
                        return Sent::Busy("its channel has no room for a frame's methods yet");
                }
                Err(errno) => {
                    println!("[hal-nv] session {}: frame {} was refused by its channel ({errno})", self.tag.0, rec.frame);
                    return Sent::Undrawn;
                }
            }
        }
        let drawn = !cur.cuts.is_empty();
        let fence = if drawn { cur.fence } else { self.last_fence };
        let mut swap = None;
        if let (Some((handle, surface)), true) = (cur.back, drawn) {
            let selected = st.native_display() && st.screen_window_owner() == Some(self.owner);
            let window = match st.commit_window_target(self.owner, rec.target, handle, surface, fence) {
                Ok(committed) if selected && (!committed || st.screen_window_owner() != Some(self.owner)) => {
                    self.display_error(st, makepad_os_nv::NvError::InvalidArg("native window present rejected"));
                    false
                }
                Ok(committed) => committed,
                Err(err) => {
                    self.display_error(st, err);
                    false
                }
            };
            if window {
                swap = Some(handle);
                #[cfg(feature = "cpu-gop")]
                if nv_bridge::cpu_gop_active() {
                    remote_input::present(self.tag.0, rec.target, surface.w, surface.h);
                }
                if WATCH_SESSION.load(Ordering::Acquire) == u64::from(self.tag.0) {
                    let _ = WATCH_FENCE.compare_exchange(0, fence, Ordering::Release, Ordering::Relaxed);
                }
                if CAPTURE_SESSION.load(Ordering::Acquire) == u64::from(self.tag.0) {
                    if let Some(words) = cur.words.take() {
                        lock(&WINDOW_RING).replace((cur.next, words.words));
                    }
                }
            }
        }
        self.frame_handed(rec, fence);
        self.in_flight.push_back(InFlight { target: rec.target, kind: rec.kind, frame: rec.frame, fence, swap, lent: drawn && rec.lent.is_some() });
        Sent::Submitted
    }

    /// The frame's 3D methods. A pass whose targets are not there and a draw whose program or
    /// buffers are not are left out.
    fn encode(&self, rec: &FrameRec, back: Option<&Surface3d>, consts_at: GpuPtr, pb: &mut PushBuf) {
        let mut p = Push3d::new(pb);
        let mut begun = false;
        let mut bank_bound = true;
        'passes: for pass in &rec.passes {
            let color = |id: &Id| self.tex.get(id).filter(|t| !t.source.format.is_depth()).and_then(Tex::surface);
            let first = if pass.color.iter().all(Id::is_none) { back.copied() } else { color(&pass.color[0]) };
            let Some(first) = first else { continue };
            let mut colors = [first; 4];
            let mut count = 1;
            for id in pass.color[1..].iter().take_while(|id| !id.is_none()) {
                let Some(surface) = color(id) else { continue 'passes };
                colors[count] = surface;
                count += 1;
            }
            let depth = match pass.depth.is_none() {
                true => None,
                false => match self.tex.get(&pass.depth).filter(|t| t.source.format.is_depth()).and_then(Tex::surface) {
                    Some(d) => Some(d),
                    None => continue,
                },
            };
            if !begun {
                begun = true;
                if let Some(open) = self.opened {
                    p.set_pools(open.tic, open.tic_entries, open.tsc, SAMPLERS);
                }
            } else {
                p.pass_barrier();
            }
            p.set_targets(&colors.each_ref()[..count], depth.as_ref());
            let (tw, th) = (first.w as f32, first.h as f32);
            let mut vp = pass.viewport;
            if !(vp.iter().all(|v| v.is_finite()) && vp[2] > 0.0 && vp[3] > 0.0) {
                vp = [0.0, 0.0, tw, th];
            }
            let mut clear_depth = (depth.is_some() && pass.load[4] == pass_load::CLEAR).then_some(pass.clear_depth);
            let base = RasterState { viewport: vp, scissor: None, cull: Cull::None, depth_test: false, depth_write: clear_depth.is_some(), depth_func: Compare::Always, blend: None, color_mask: 0xF };
            p.set_raster(&base);
            for k in 1..count { p.set_target_blend(k as u32, base.blend); }
            for k in 0..count {
                if pass.load[k] == pass_load::CLEAR {
                    p.clear(Some((k as u8, pass.clear[k])), clear_depth.take());
                }
            }
            if clear_depth.is_some() {
                p.clear(None, clear_depth);
            }
            let mut last_raster = base;
            let (mut last_pipe, mut last_vb, mut last_inst, mut last_ib) = (None, None, None, None);
            for d in &rec.draws[pass.draws.0..pass.draws.1] {
                let unavailable = rec.pending_samples[d.pending_samples.0..d.pending_samples.1].iter().any(|sample| match sample {
                    Sample::Borrow(i) => !rec.borrows[*i].ready,
                    Sample::Local(id) if id.is_none() => self.zero.ptr().is_none(),
                    Sample::Local(id) => self.tex.get(id).and_then(|t| t.store.ptr()).is_none(),
                });
                if unavailable { continue }
                let Some(pipe) = self.pipe.get(&d.pipeline) else { continue };
                let (Some(vs), Some(fs)) = (pipe.code[0].ptr(), pipe.code[1].ptr()) else { continue };
                let Some((vb, vb_len)) = self.buf.get(&d.vb).and_then(|b| Some((b.store.ptr()?, b.size))) else { continue };
                let vertex = VertexStream { ptr: vb, len: vb_len, stride: pipe.bin.geometry_stride(), per_instance: false };
                let instance = if pipe.bin.instance_words != 0 {
                    let Some((ptr, len)) = self.buf.get(&d.inst.id).and_then(|b| Some((b.store.ptr()?, b.size))) else { continue };
                    Some(VertexStream { ptr, len, stride: pipe.bin.instance_stride(), per_instance: true })
                } else { None };
                let wide = d.flags & Draw::INDEX_U32 != 0;
                let index = match d.ib.is_none() {
                    true => None,
                    false => match self.buf.get(&d.ib).and_then(|b| Some((b.store.ptr()?, b.size))) {
                        Some(ib) => Some(ib),
                        None => continue,
                    },
                };
                // A scissor is in the viewport's coordinates; one that leaves nothing draws nothing.
                let scissor = match d.scissor.iter().any(|v| v.is_nan()) {
                    true => None,
                    false => {
                        let (x0, y0) = ((vp[0] + d.scissor[0]).clamp(0.0, tw), (vp[1] + d.scissor[1]).clamp(0.0, th));
                        let (x1, y1) = ((vp[0] + d.scissor[0] + d.scissor[2]).clamp(0.0, tw), (vp[1] + d.scissor[1] + d.scissor[3]).clamp(0.0, th));
                        let rect = [x0.round() as u32, y0.round() as u32, (x1 - x0).round().max(0.0) as u32, (y1 - y0).round().max(0.0) as u32];
                        if rect[2] == 0 || rect[3] == 0 {
                            continue;
                        }
                        Some(rect)
                    }
                };
                let raster = RasterState {
                    scissor,
                    cull: match Draw::cull_mode(d.flags) {
                        Some(CullMode::Back) => Cull::Back,
                        Some(CullMode::Front) => Cull::Front,
                        _ => Cull::None,
                    },
                    depth_test: depth.is_some(),
                    depth_write: depth.is_some() && d.flags & Draw::DEPTH_WRITE != 0,
                    depth_func: if d.flags & Draw::DEPTH_GREATER != 0 { Compare::Greater } else { Compare::LessEqual },
                    blend: resolve_blend(d.flags, pipe.blend),
                    ..base
                };
                if raster != last_raster {
                    p.set_raster(&raster);
                    if raster.blend != last_raster.blend {
                        for k in 1..count { p.set_target_blend(k as u32, raster.blend); }
                    }
                    last_raster = raster;
                }
                // Attributes belong to the pipeline even if both stream descriptors match.
                let changed_pipe = last_pipe != Some(d.pipeline);
                if changed_pipe || last_vb != Some(vertex) || last_inst != instance {
                    let streams = [vertex, instance.unwrap_or(vertex)];
                    p.set_streams(&streams[..1 + usize::from(instance.is_some())], &pipe.attrs);
                    last_vb = Some(vertex);
                    last_inst = instance;
                }
                if d.bank.1 != 0 {
                    let at = GpuPtr(consts_at.0 + d.bank.0 as u64);
                    p.set_cbuf0(Stage::Vertex, at, d.bank.1 as u32);
                    p.set_cbuf0(Stage::Fragment, at, d.bank.1 as u32);
                } else if bank_bound {
                    p.unbind_cbuf0(Stage::Vertex);
                    p.unbind_cbuf0(Stage::Fragment);
                }
                bank_bound = d.bank.1 != 0;
                if changed_pipe {
                    p.set_programs(&StageCode { addr: vs, reg_count: u32::from(pipe.bin.vertex.reg_count) }, &StageCode { addr: fs, reg_count: u32::from(pipe.bin.fragment.reg_count) });
                    last_pipe = Some(d.pipeline);
                }
                if let Some((ib, len)) = index {
                    if last_ib != Some((ib, len, wide)) {
                        p.set_index_buffer(ib, len, wide);
                        last_ib = Some((ib, len, wide));
                    }
                }
                let whole = [[0, d.inst.count]];
                let runs = if d.ranges.0 == d.ranges.1 { &whole[..] } else { &rec.ranges[d.ranges.0..d.ranges.1] };
                for &[start, rows] in runs {
                    match index {
                        Some(_) => p.draw_indexed(d.index[0], d.index[1], wide, d.inst.off + start, rows),
                        None => p.draw(d.index[0], d.index[1], d.inst.off + start, rows),
                    }
                }
            }
        }
    }

    fn replace_pool(&mut self, pool: Option<PoolAt>) {
        if let (Some(pool), Some(open)) = (pool, self.opened.as_mut()) {
            open.tic = pool.ptr;
            open.tic_entries = pool.entries;
            if let Some(old) = pool.old {
                self.free(vec![old], Vec::new(), None);
            }
        }
    }

    fn publish(&self) {
        lock(&INFO).insert(self.tag.0, SessionInfo { host_soft: self.budget.host_soft, host_bytes: self.budget.charged(), slowed_batches: self.budget.slowed_batches,
            superseded_frames: self.budget.superseded_frames, buffer_uploads: self.buffer_uploads, owner: self.owner, chid: self.chid, flips: self.flips, frames_done: self.frames_done, frames_shown: self.frames_shown, fault: self.fault });
    }
}

/// What the HAL's side and the worker share: the sessions that wait for the GPU or found the
/// bridge taken, told to look again at every fence interrupt and after every job.
struct Shared {
    wants: Mutex<BTreeSet<u32>>,
}

struct Worker {
    jobs: SyncSender<Job>,
    done: Receiver<Done>,
    shared: Arc<Shared>,
    thread: Option<JoinHandle<()>>,
    interrupt: Option<JoinHandle<()>>,
}

impl Worker {
    fn want(&self, sid: u32, want: bool, bridge_busy: bool) {
        let mut wants = lock(&self.shared.wants);
        if !want {
            wants.remove(&sid);
            return;
        }
        if wants.insert(sid) || bridge_busy {
            drop(wants);
            // A fence can arrive after this session's check but before its subscription, even
            // when others already subscribed. A busy bridge also needs a look once released:
            // the holder need not submit anything that will produce an IRQ.
            let _ = self.jobs.try_send(Job::Watch);
        }
    }
}

// The worker owns these bytes. A larger table can therefore be built without reading the GPU.
struct WorkerSess {
    tic: (u32, GpuPtr, u32),
    tic_bytes: Vec<u8>,
}

enum Completion {
    Session(Done),
    Pixels(u32, Sender<Option<Pixels>>, Option<Pixels>),
}

// Each owner runs one sequential job. Awaiting a bridge operation yields its HalTask to the
// scheduler. Nothing on this thread blocks on a fence; the job resumes with the operation's
// result on a later turn. Only this worker accesses the slot or polls the job.
enum Slot {
    Idle,
    Task(HalTask),
    Result(Result<HalOut, i32>),
}

#[derive(Clone)]
struct Steps(Rc<RefCell<Slot>>);

impl Steps {
    async fn run(&self, op: HalOp) -> Result<HalOut, i32> {
        *self.0.borrow_mut() = Slot::Task(HalTask::new(op));
        poll_fn(|_| {
            let mut slot = self.0.borrow_mut();
            if matches!(*slot, Slot::Result(_)) {
                let Slot::Result(result) = std::mem::replace(&mut *slot, Slot::Idle) else { unreachable!() };
                Poll::Ready(result)
            } else {
                Poll::Pending
            }
        }).await
    }

    async fn alloc(&self, owner: u64, bytes: u64, kind: AllocKind) -> Result<(u32, GpuPtr), i32> {
        match self.run(HalOp::Alloc { owner, bytes, kind }).await? {
            HalOut::Alloc(handle, ptr) => Ok((handle, ptr)),
            _ => Err(-ENODEV),
        }
    }

    async fn write(&self, owner: u64, handle: u32, at: usize, bytes: Vec<u8>, kind: WriteKind) -> Result<(), i32> {
        self.run(HalOp::Write { owner, handle: handle.into(), at: at as u64, bytes, kind }).await.map(|_| ())
    }
}

type JobFuture = Pin<Box<dyn Future<Output = (Completion, Option<WorkerSess>)>>>;

struct Active {
    tag: Tag,
    steps: Steps,
    job: JobFuture,
    waiting: Option<Wait>,
}

impl Active {
    fn new(job: Job, tag: Tag, session: Option<WorkerSess>) -> Self {
        let steps = Steps(Rc::new(RefCell::new(Slot::Idle)));
        Self { tag, job: Box::pin(run_job(job, steps.clone(), session)), steps, waiting: None }
    }

    /// Drive at most one device step per owner per turn, then resume its issuing code. The only
    /// source of a wake for the future is its own slot being filled here.
    fn turn(&mut self, bridge: Option<&mut GpuBridgeState>) -> Option<(Completion, Option<WorkerSess>)> {
        let mut slot = self.steps.0.borrow_mut();
        if let Slot::Task(task) = &mut *slot {
            match bridge.ok_or(-ENODEV).and_then(|st| st.hal_step(task).map_err(nv_bridge::nv_errno)) {
                Ok(Step::Wait(wait)) => {
                    self.waiting = Some(wait);
                    return None;
                }
                Ok(Step::Done(out)) => *slot = Slot::Result(Ok(out)),
                Err(errno) => *slot = Slot::Result(Err(errno)),
            }
        }
        drop(slot);
        self.waiting = None;
        match self.job.as_mut().poll(&mut Context::from_waker(Waker::noop())) {
            Poll::Ready(result) => Some(result),
            Poll::Pending => None,
        }
    }
}

#[derive(Default)]
struct Scheduler {
    queues: BTreeMap<u64, VecDeque<Job>>,
    active: BTreeMap<u64, Active>,
    sessions: BTreeMap<Tag, WorkerSess>,
}

impl Scheduler {
    fn accept(&mut self, job: Job) {
        if let Some((owner, _)) = job.identity() {
            self.queues.entry(owner).or_default().push_back(job);
        }
    }

    fn turn(&mut self, mut bridge: Option<&mut GpuBridgeState>) -> Vec<Completion> {
        self.queues.retain(|&owner, queue| {
            if let std::collections::btree_map::Entry::Vacant(slot) = self.active.entry(owner) {
                let job = queue.pop_front().unwrap();
                let (_, tag) = job.identity().unwrap();
                slot.insert(Active::new(job, tag, self.sessions.remove(&tag)));
            }
            !queue.is_empty()
        });
        let mut answers = Vec::new();
        self.active.retain(|_, active| {
            let Some((answer, session)) = active.turn(bridge.as_deref_mut()) else { return true };
            if let Some(session) = session {
                self.sessions.insert(active.tag, session);
            }
            answers.push(answer);
            false
        });
        answers
    }

    fn ready(&self) -> bool {
        self.active.values().any(|a| a.waiting.is_none()) || self.queues.keys().any(|o| !self.active.contains_key(o))
    }

    fn deadline(&self) -> Option<u64> {
        self.active.values().filter_map(|a| a.waiting.as_ref().map(|w| w.deadline_ms)).min()
    }
}

// A PCI IRQ wait has no job-mailbox input. This one long-lived waiter wakes the worker on an
// IRQ, while a newly arrived owner can wake it directly even if no GPU channel raises an IRQ.
fn irq_waiter(arms: Receiver<(u32, u32, u32)>, jobs: SyncSender<Job>, tx: &'static nv_bridge::PalNvTransport) {
    for (irq, seq, timeout_ms) in arms {
        WORKER_WAITS.fetch_add(1, Ordering::Relaxed);
        let result = tx.wait_irq(irq, seq, timeout_ms);
        if jobs.send(Job::Interrupt(result)).is_err() {
            break;
        }
    }
}

/// How the worker tells a session of an answer: counted first, then rung.
struct Bells {
    progress: Arc<AtomicU64>,
    sessions: SessionBells,
}

impl Bells {
    fn ring(&self, sid: u32) {
        self.progress.fetch_add(1, Ordering::Release);
        self.sessions.ring(sid, true);
    }
}

/// The lost device booted again, with the VM provider that hands out its channels.
fn restart_device() -> Result<Screen, String> {
    nv_bridge::restart_display()?;
    register_guests();
    nv_bridge::bridge().as_ref().map(Screen::of).ok_or_else(|| "the GPU bridge went away".into())
}

fn register_guests() {
    #[cfg(feature = "gpu-pci")]
    match nv_bridge::guest_factory() {
        Ok(open) => makepad_os_relax_host::register_nv(open),
        Err(e) => eprintln!("[devhub] NVIDIA VM provider unavailable: {e:?}"),
    }
}

fn worker_main(jobs: Receiver<Job>, done: Sender<Done>, shared: Arc<Shared>, bells: Bells,
               tx: &'static nv_bridge::PalNvTransport, mut irq: Option<u32>, timeout_ms: u32, arm: Sender<(u32, u32, u32)>) {
    let waits = irq.is_some();
    let mut scheduler = Scheduler::default();
    let mut stopping = false;
    let mut armed = false;
    let mut incoming = None;
    loop {
        // Cap draining at one mailbox's capacity so producers cannot starve the device turn.
        for job in incoming.take().into_iter().chain(jobs.try_iter().take(JOB_QUEUE)) {
            match job {
                Job::Stop => stopping = true,
                Job::Interrupt(result) => {
                    armed = false;
                    match result {
                        // The watchdog also looks for faults that only signal GSP.
                        Ok(_) | Err(makepad_os_nv::NvError::GspTimeout(_) | makepad_os_nv::NvError::Pci(-4)) => {}
                        Err(err) => {
                            println!("[hal-nv] fence IRQ lost ({err}), using timed semaphore checks");
                            irq = None;
                        }
                    }
                }
                Job::Restart { wake, reply } => {
                    // What the sessions had under way went with the old device.
                    scheduler = Scheduler::default();
                    let screen = restart_device();
                    if screen.is_ok() {
                        irq = nv_bridge::bridge().as_ref().and_then(|st| st.fence_irq()).filter(|_| waits);
                    }
                    let _ = reply.send(screen);
                    wake.into_iter().for_each(|sid| bells.ring(sid));
                }
                job => scheduler.accept(job),
            }
        }
        // Snapshot before checking fences, so a completion between this turn
        // and arming the waiter cannot be lost.
        let snapshot = if armed { None } else {
            tx.fence_snapshot(irq).unwrap_or_else(|err| {
                println!("[hal-nv] cannot sample fence IRQ ({err}), using timed semaphore checks");
                irq = None;
                None
            })
        };
        let (answers, retiring, retry_ms) = {
            let mut bridge = nv_bridge::bridge();
            let watched = WATCH_SESSION.load(Ordering::Acquire);
            if watched != u64::MAX && WATCH_ANSWERED.load(Ordering::Acquire) == 0 {
                let fence = WATCH_FENCE.load(Ordering::Acquire);
                if fence != 0 && bridge.as_mut().and_then(|st| {
                    let before = st.fence_waits();
                    let poll = st.hal_poll(owner_of(watched as u32));
                    nv_bridge::WAITS_UNDER_BRIDGE.fetch_add(st.fence_waits() - before, Ordering::Relaxed);
                    poll
                })
                    .is_some_and(|(done, fault)| fault.is_none() && done >= fence) {
                    READY_TURNS.fetch_add(1, Ordering::Release);
                }
            }
            let answers = scheduler.turn(bridge.as_mut());
            let retiring = bridge.as_mut().is_some_and(|st| st.advance_fences());
            if let Some(st) = bridge.as_mut() { st.dispatch_boost(); }
            // Without a vector, allow retries within a refresh period. No
            // work means no timeout and no wakeups on either path.
            let retry_ms = irq.is_none().then(|| bridge.as_ref().map_or(u64::from(timeout_ms), |st| {
                st.screen_beat_ns().div_ceil(4_000_000)
            }).max(1));
            (answers, retiring, retry_ms)
        };
        for answer in answers {
            let sid = match answer {
                Completion::Session(answer) => {
                    let sid = answer.tag().0;
                    if done.send(answer).is_err() { return }
                    sid
                }
                Completion::Pixels(sid, reply, pixels) => {
                    let _ = reply.send(pixels);
                    sid
                }
            };
            JOBS_DONE.fetch_add(1, Ordering::Release);
            bells.ring(sid);
        }
        let wants: Vec<u32> = lock(&shared.wants).iter().copied().collect();
        for &sid in &wants {
            bells.ring(sid);
        }
        if scheduler.ready() {
            continue;
        }
        if stopping && scheduler.active.is_empty() && !retiring {
            break;
        }
        let now_ms = tx.monotonic_ns() / 1_000_000;
        let mut remaining = scheduler.deadline().map(|deadline| deadline.saturating_sub(now_ms));
        if remaining == Some(0) { continue }
        if retiring || !wants.is_empty() || remaining.is_some() {
            if let Some((handle, seq)) = snapshot {
                let delay = remaining.unwrap_or(u64::MAX).min(u64::from(timeout_ms)).max(1) as u32;
                if arm.send((handle, seq, delay)).is_err() { break }
                armed = true;
            } else if let Some(retry) = retry_ms {
                remaining = Some(remaining.map_or(retry, |left| left.min(retry)));
            }
        }
        incoming = match remaining {
            Some(ms) => match jobs.recv_timeout(std::time::Duration::from_millis(ms)) {
                Ok(job) => Some(job),
                Err(mpsc::RecvTimeoutError::Timeout) => None,
                Err(mpsc::RecvTimeoutError::Disconnected) => break,
            },
            None => match jobs.recv() {
                Ok(job) => Some(job),
                Err(_) => break,
            },
        };
    }
}

async fn open_session(steps: &Steps, owner: u64) -> Result<(u32, Opened, WorkerSess), i32> {
    let HalOut::Opened(open) = steps.run(HalOp::Open { owner }).await? else { return Err(-ENODEV) };
    let (tsc_handle, tsc) = steps.alloc(owner, 32 * u64::from(SAMPLERS), AllocKind::Buffer).await?;
    steps.write(owner, tsc_handle, 0, sampler_pool(), WriteKind::Ordered).await?;
    let (pool, tic) = steps.alloc(owner, 32 * u64::from(TIC_FIRST), AllocKind::Buffer).await?;
    let opened = Opened { quota: open.quota, staging: open.staging, tsc, tic, tic_entries: TIC_FIRST };
    Ok((open.chid, opened, WorkerSess { tic: (pool, tic, TIC_FIRST), tic_bytes: vec![0; 32 * TIC_FIRST as usize] }))
}

async fn run_job(job: Job, steps: Steps, mut session: Option<WorkerSess>) -> (Completion, Option<WorkerSess>) {
    let answer = match job {
        Job::Open { tag, owner } => {
            let result = match open_session(&steps, owner).await {
                Ok((chid, opened, ws)) => {
                    session = Some(ws);
                    Ok((chid, opened))
                }
                Err(errno) => {
                    let _ = steps.run(HalOp::Close { owner }).await;
                    Err(errno)
                }
            };
            Done::Open { tag, result }
        }
        Job::Store { tag, owner, key, bytes, tic } => {
            let mut pool = None;
            let kind = match key {
                Key::Tex(_) if tic.is_some() => AllocKind::SampledTexture,
                Key::Tex(_) | Key::Zero | Key::ScreenScratch(..) => AllocKind::Image,
                Key::Buf(_) | Key::Consts(_) => AllocKind::Buffer,
            };
            let mut result = steps.alloc(owner, bytes, kind).await;
            if let (Ok((handle, ptr)), Some(entry)) = (result, tic) {
                match place_tic(&steps, owner, session.as_mut(), ptr, entry).await {
                    Ok(grown) => pool = grown,
                    Err(errno) => {
                        let _ = steps.run(HalOp::Free { owner, handle: handle.into() }).await;
                        result = Err(errno);
                    }
                }
            }
            Done::Store { tag, key, bytes, tic, result, pool }
        }
        Job::Share { tag, owner, from, handle, key, tic } => {
            let mut pool = None;
            let result = match steps.run(HalOp::Share { owner, from, handle: handle.into() }).await {
                Ok(HalOut::Shared(ptr)) => match place_tic(&steps, owner, session.as_mut(), ptr, tic).await {
                    Ok(grown) => { pool = grown; Ok((handle, ptr)) }
                    Err(errno) => {
                        let _ = steps.run(HalOp::Unshare { owner, handle: handle.into() }).await;
                        Err(errno)
                    }
                },
                Ok(_) => Err(-ENODEV),
                Err(errno) => Err(errno),
            };
            Done::Share { tag, key, result, pool }
        }
        Job::Unshare { tag, owner, handle, tic } => {
            let ok = steps.run(HalOp::Unshare { owner, handle: handle.into() }).await.is_ok();
            Done::Free { tag, tic: if ok { tic } else { None } }
        }
        Job::Code { tag, owner, id, images: [vertex, fragment] } => {
            let result = steps.run(HalOp::Code { owner, vertex, fragment }).await.and_then(|out| match out {
                HalOut::Code(stages) => Ok(stages),
                _ => Err(-ENODEV),
            });
            Done::Code { tag, id, result }
        }
        Job::Swap { tag, owner, window, w, h } => {
            let result = steps.run(HalOp::Swap { owner, w, h }).await.and_then(|out| match out {
                HalOut::Swap(swap) => Ok(swap),
                _ => Err(-ENODEV),
            });
            Done::Swap { tag, window, w, h, result }
        }
        Job::Free { tag, owner, handles, swaps, tic } => {
            for swap in swaps {
                if let Err(errno) = steps.run(HalOp::SwapFree { owner, swap: swap.into() }).await {
                    println!("[hal-nv] session {}: swap chain {swap} was not freed ({errno})", tag.0);
                }
            }
            for handle in handles {
                if let Err(errno) = steps.run(HalOp::Free { owner, handle: handle.into() }).await {
                    println!("[hal-nv] session {}: buffer {handle} was not freed ({errno})", tag.0);
                }
            }
            Done::Free { tag, tic }
        }
        Job::Close { tag, owner } => {
            let _ = steps.run(HalOp::Close { owner }).await;
            session = None;
            Done::Closed { tag }
        }
        Job::ReadFront { tag, owner, source, reply } => {
            let pixels = match steps.run(HalOp::ReadFront { owner, source }).await {
                Ok(HalOut::Front(Some((w, h, rgba)))) => Some(Pixels { w, h, rgba }),
                _ => None,
            };
            return (Completion::Pixels(tag.0, reply, pixels), session);
        }
        Job::Restart { .. } | Job::Watch | Job::Interrupt(_) | Job::Stop => unreachable!(),
    };
    (Completion::Session(answer), session)
}

// Publish the CPU mirror and new pool handle only after the write succeeds.
async fn place_tic(steps: &Steps, owner: u64, session: Option<&mut WorkerSess>, ptr: GpuPtr, entry: TicEntry) -> Result<Option<PoolAt>, i32> {
    let ws = session.ok_or(-ENODEV)?;
    let image = Surface3d::image(ptr, entry.w, entry.h, entry.format).map_err(nv_bridge::nv_errno)?;
    let words = Tic::from_surface(&image).encode().map_err(nv_bridge::nv_errno)?;
    let header = tic::entry_bytes(&words);
    let at = 32 * entry.index as usize;
    if entry.index < ws.tic.2 {
        // A nonzero slot was bound before. Order its replacement behind GR.
        let kind = if ws.tic_bytes[at..at + 32] == [0; 32] { WriteKind::FreshTic } else { WriteKind::Ordered };
        steps.write(owner, ws.tic.0, at, header.to_vec(), kind).await?;
        ws.tic_bytes[at..at + 32].copy_from_slice(&header);
        return Ok(None);
    }
    let entries = (entry.index + 1).next_power_of_two();
    let (handle, ptr) = steps.alloc(owner, 32 * u64::from(entries), AllocKind::Buffer).await?;
    let mut bytes = ws.tic_bytes.clone();
    bytes.resize(32 * entries as usize, 0);
    bytes[at..at + 32].copy_from_slice(&header);
    if let Err(errno) = steps.write(owner, handle, 0, bytes, WriteKind::FreshTic).await {
        let _ = steps.run(HalOp::Free { owner, handle: handle.into() }).await;
        return Err(errno);
    }
    let old = ws.tic.0;
    ws.tic = (handle, ptr, entries);
    ws.tic_bytes.resize(32 * entries as usize, 0);
    ws.tic_bytes[at..at + 32].copy_from_slice(&header);
    Ok(Some(PoolAt { ptr, entries, old: Some(old) }))
}

/// The monitor's row of the display inventory, where the driver does not name its connector.
const MONITOR_OUTPUT: &str = "HDMI-A-1";
/// How often an output change looks whether the display and the encoder are done.
const OUTPUT_STEP_NS: u64 = 1_000_000;

/// The display a booted device drives.
struct Screen {
    /// Its size and frame time, where the device drives it natively.
    native: Option<(u32, u32, u64)>,
    refresh_hz: f64,
    listed: Option<DisplayInventory>,
    hw_cursor: bool,
}

impl Screen {
    fn of(st: &GpuBridgeState) -> Self {
        let native = st.native_display();
        Self {
            native: native.then(|| st.screen_mode()).flatten().map(|(w, h, _)| (w, h, st.screen_beat_ns())),
            refresh_hz: st.screen_refresh_hz(),
            listed: native.then(|| st.display_inventory()).flatten(),
            hw_cursor: st.cursor_available(),
        }
    }
}

/// What the desktop asked the output to become.
#[derive(Clone)]
enum OutputChange {
    /// The virtual display, or the monitor again.
    Virtual(Option<VirtualDisplay>),
    /// The monitor's mode of this size and refresh. The request is answered once the monitor
    /// shows it, or the mode before again.
    Mode { width: u32, height: u32, refresh_mhz: u32, req: u64, tag: u32, asked: Option<String> },
}

/// The displays as the desktop knows them, and the change it asked for.
#[derive(Default)]
struct Displays {
    /// The monitor's size and refresh as measured (0 Hz while its frames have not been timed).
    monitor: (u32, u32, f64),
    /// The monitor and its modes as the driver read them, where it reads them.
    listed: Option<DisplayInventory>,
    /// The request that got the mode the monitor shows, as the desktop wrote it. None: the
    /// request without a mode.
    mode_asked: Option<String>,
    /// The mode a request named that the monitor did not follow while it could not go back to
    /// the one before either, and why.
    mode_failed: Option<(String, String)>,
    virtual_display: Option<VirtualDisplay>,
    hw_cursor: bool,
    /// The session that asked, and what for.
    change: Option<(u32, OutputChange)>,
    next_step: Option<u64>,
    /// Answers to requests: session, request, its command's tag, why it was refused.
    answers: Vec<(u32, u64, u32, Option<String>)>,
    generation: u64,
    /// The inventory changed since the desktop was told.
    changed: bool,
}

impl Displays {
    fn new(screen: Screen, generation: u64) -> Self {
        let monitor = screen.native.map_or((0, 0, 0.0), |(w, h, _)| (w, h, screen.refresh_hz));
        let mut displays = Self { monitor, listed: screen.listed, hw_cursor: screen.hw_cursor, generation, ..Default::default() };
        displays.mode_asked = displays.mode_as_asked();
        displays
    }

    fn cursor_flag(&self) -> u32 {
        if self.hw_cursor && self.virtual_display.is_none() { info_flags::HW_CURSOR } else { 0 }
    }

    fn monitor_output(&self) -> &str {
        self.listed.as_ref().map_or(MONITOR_OUTPUT, |listed| listed.connector.as_str())
    }

    /// The monitor's preferred mode and every mode it can be switched to, largest and fastest
    /// first: as the driver read them, else the one mode it runs.
    fn monitor_modes(&self) -> (Option<(u32, u32, f64)>, Vec<(u32, u32, f64)>) {
        let hz = |mode: &ScanoutMode| (mode.width, mode.height, f64::from(mode.refresh_mhz) / 1000.0);
        match &self.listed {
            Some(listed) => (listed.native.as_ref().map(hz), normalize_modes(listed.modes.iter().map(hz))),
            None => (Some(self.monitor), vec![self.monitor]),
        }
    }

    /// The listed mode a request names. Without a mode (or with an empty one) it is the
    /// monitor's own size at its fastest rate, as the desktop's menu reads such a request.
    fn named_mode(&self, mode: Option<&str>) -> Option<(u32, u32, f64)> {
        let (native, modes) = self.monitor_modes();
        let (w, h, hz) = match mode.map(str::trim).filter(|mode| !mode.is_empty()) {
            Some(mode) => parse_mode_string(mode)?,
            None => {
                let (w, h, _) = native.or_else(|| modes.first().copied())?;
                (w, h, None)
            }
        };
        match_mode_rate(&modes, w, h, hz).map(|hz| (w, h, hz))
    }

    /// The monitor runs that mode: the rates are told apart by their whole hertz, as requests are.
    fn shows(&self, (w, h, hz): (u32, u32, f64)) -> bool {
        (w, h, hz.round()) == (self.monitor.0, self.monitor.1, self.monitor.2.round())
    }

    /// The request that gets the mode the monitor runs: none where one without a mode gets it.
    fn mode_as_asked(&self) -> Option<String> {
        let (w, h, hz) = self.monitor;
        (hz > 0.0 && !self.named_mode(None).is_some_and(|mode| self.shows(mode))).then(|| format!("{w}x{h}@{}", hz.round() as u32))
    }

    /// The monitor runs the mode `asked` names: the inventory says so from now on.
    fn mode_shown(&mut self, asked: Option<String>) {
        (self.mode_asked, self.mode_failed) = (asked, None);
    }

    /// What the WM reads: the monitor's row, and while the output is virtual that one's before it
    /// as the only screen.
    fn inventory(&self) -> LinuxDisplaySnapshot {
        let (w, h, hz) = self.monitor;
        let on = self.virtual_display.is_none();
        let (native, modes) = self.monitor_modes();
        let listed = self.listed.as_ref();
        let mut outputs = vec![LinuxDisplayOutput {
            name: self.monitor_output().into(), width: if on { w } else { 0 }, height: if on { h } else { 0 },
            refresh_hz: if on { hz } else { 0.0 }, active: on,
            status: if on { "active" } else { "not driven: the virtual display is the desktop" }.into(),
            monitor: listed.map_or_else(String::new, |listed| listed.monitor.clone()),
            fingerprint: listed.map(|listed| listed.fingerprint).filter(|&edid| edid != 0).unwrap_or(u64::from(w) << 32 | u64::from(h)),
            pci: listed.map(|listed| listed.bus.clone()),
            native, modes, mode_override: self.mode_asked.clone(),
            requested: self.mode_failed.as_ref().map(|(mode, _)| mode.clone()),
            error: self.mode_failed.as_ref().map(|(_, why)| why.clone()),
            ..Default::default()
        }];
        let (mut name, mut width, mut height) = (self.monitor_output(), w, h);
        if let Some(v) = self.virtual_display {
            (name, width, height) = (VIRTUAL_OUTPUT, v.width, v.height);
            outputs.insert(0, LinuxDisplayOutput { name: name.into(), width, height, refresh_hz: v.refresh_hz(), active: true,
                status: "active (virtual)".into(), modes: vec![(width, height, v.refresh_hz())], ..Default::default() });
        }
        let screens = vec![LinuxDisplayScreen { name: name.into(), outputs: vec![name.into()], optimise_for: name.into(), x: 0, y: 0, width, height, primary: true }];
        LinuxDisplaySnapshot { direct: true, outputs, screens, virtual_display: self.virtual_display, ..Default::default() }
    }
}

fn next_frame_beat(now: u64, previous: u64, beat_ns: u64, vblank: Option<u64>) -> u64 {
    let beat = beat_ns.max(1);
    let Some(phase) = vblank.filter(|&t| t <= now) else {
        let next = previous.saturating_add(beat);
        return if next > now { next } else { now.saturating_add(beat) };
    };
    let left = beat - (now - phase) % beat;
    // The last poll can have observed the latch slightly later than this
    // one's deadline. Avoid announcing two frames a fraction of a beat apart.
    let next = now.saturating_add(left);
    if left <= (beat / 8).clamp(1, 1_000_000) { next.saturating_add(beat) } else { next }
}

pub struct Direct3dChannel {
    host_soft: u64,
    initial_quota: [u64; 2],
    device: HalInfo,
    native_screen: Option<(u32, u32, u64)>,
    displays: Displays,
    direct_windows: Vec<(u32, Id)>,
    pending_os_geom: Vec<(u32, Id, bool)>,
    /// Windows that asked for a frame, and when it is due.
    frame_asks: Vec<(u32, Id, u64)>,
    next_beat: u64,
    last_vblank_ns: Option<u64>,
    budget_session: u32,
    /// Private HAL for isolated gates, or the process-global HAL used by Cx.
    private_hal: Option<std::sync::Weak<makepad_hal::Hal>>,
    progress: Arc<AtomicU64>,
    ctx: BackendCtx,
    sess: BTreeMap<u32, Sess>,
    worker: Worker,
    /// Counts the sessions made, for their tags.
    epoch: u32,
    /// Closes the worker's queue had no room for.
    closing: VecDeque<Job>,
    /// One fault stops every session, and the device can be booted again.
    restarts: bool,
    recovery: Recovery,
    /// The worker's answer to a boot under way.
    restart: Option<Receiver<Result<Screen, String>>>,
}

impl Direct3dChannel {
    /// The backend over the booted bridge, with its worker started. `Hal::register_backend`
    /// takes it under `backend_id::NVCHANNEL`.
    #[cfg(feature = "selftest")]
    pub fn register(hal: &Arc<makepad_hal::Hal>) {
        let instance = Arc::downgrade(hal);
        hal.register_backend(backend_id::NVCHANNEL, Box::new(move |ctx| Self::new(ctx, Some(instance.clone()))));
    }

    pub fn register_global() {
        makepad_hal::Hal::global().register_backend(backend_id::NVCHANNEL, Box::new(|ctx| Self::new(ctx, None)));
        #[cfg(feature = "gpu-pci")]
        {
            #[cfg(feature = "cpu-gop")]
            if nv_bridge::cpu_gop_active() { return; }
            register_guests();
        }
    }

    fn new(ctx: &BackendCtx, private_hal: Option<std::sync::Weak<makepad_hal::Hal>>) -> Result<Box<dyn Backend>, String> {
        use makepad_os_core::abi::{SFI_ARENA_STRIDE, VA_DOM_STATIC_BASE, VA_SFI_BASE};
        // Every isolated client occupies one arena in this range.
        let domains = (VA_DOM_STATIC_BASE - VA_SFI_BASE) / SFI_ARENA_STRIDE;
        // Size soft host-staging headroom to a practical share of free RAM rather
        // than dividing by all 512 theoretical SFI virtual arena slots.
        let host_share = 16u64.min(domains.max(1));
        let progress = Arc::new(AtomicU64::new(0));
        let (irq, timeout_ms, host_soft, initial_quota, device, restarts, screen) = section(|st| (
            st.fence_irq(),
            st.fence_timeout_ms(),
            st.free_host_bytes() / host_share,
            [st.hal_quota(false), st.hal_quota(true)],
            st.hal_device(),
            st.native_display() && st.shared_graphics_queue(),
            Screen::of(st),
        )).ok_or("the GPU bridge is not up, or taken")?;
        let native_screen = screen.native;
        let displays = Displays::new(screen, 1);
        let transport = nv_bridge::transport().ok_or("the GPU transport is not up")?;
        let (jobs, rx) = mpsc::sync_channel(JOB_QUEUE);
        let (tx, done) = mpsc::channel();
        let shared = Arc::new(Shared { wants: Mutex::new(BTreeSet::new()) });
        let theirs = shared.clone();
        let bells = Bells { progress: progress.clone(), sessions: ctx.sessions.clone() };
        let (arm, arms) = mpsc::channel();
        let irq_jobs = jobs.clone();
        let interrupt = irq.map(|_| std::thread::Builder::new().name("hal-nv-irq".into())
            .spawn(move || irq_waiter(arms, irq_jobs, transport))).transpose()
            .map_err(|err| format!("the fence interrupt waiter did not start: {err}"))?;
        let thread = match std::thread::Builder::new().name("hal-nv-worker".into())
            .spawn(move || worker_main(rx, tx, theirs, bells, transport, irq, timeout_ms, arm)) {
            Ok(thread) => thread,
            Err(err) => {
                if let Some(waiter) = interrupt { let _ = waiter.join(); }
                return Err(format!("the channel backend's worker did not start: {err}"));
            }
        };
        Ok(Box::new(Direct3dChannel { ctx: ctx.clone(), private_hal, host_soft, initial_quota, device, native_screen, displays, direct_windows: Vec::new(), pending_os_geom: Vec::new(), frame_asks: Vec::new(), next_beat: 0, last_vblank_ns: None, budget_session: HOST, progress, sess: BTreeMap::new(), worker: Worker { jobs, done, shared, thread: Some(thread), interrupt }, epoch: 0, closing: VecDeque::new(), restarts, recovery: Recovery::default(), restart: None }))
    }

    /// The desktop's display request: the virtual display or the monitor again, answered at the
    /// next step, or another mode of the monitor, answered once the monitor shows it or the
    /// mode before again. The new inventory follows once the output has changed.
    fn display_command(&mut self, sid: u32, req: u64, command: DisplayCommand) {
        let tag = command.tag() as u32;
        let refused = match command {
            _ if self.native_screen.is_none() => Some("no display is driven here".to_string()),
            _ if !self.direct_windows.iter().any(|&(owner, _)| owner == sid) => Some("this session does not own the display".to_string()),
            _ if matches!(self.displays.change, Some((_, OutputChange::Mode { .. }))) => Some("the monitor is changing its mode".to_string()),
            DisplayCommand::Virtual(wanted) => {
                self.displays.change = Some((sid, OutputChange::Virtual(wanted)));
                None
            }
            DisplayCommand::Mode { name, .. } if name != self.displays.monitor_output() => Some(format!("there is no output {name}")),
            DisplayCommand::Mode { .. } if self.displays.change.is_some() => Some("the output is changing".to_string()),
            DisplayCommand::Mode { .. } if self.displays.virtual_display.is_some() => Some("the monitor is not driven: the virtual display is the desktop".to_string()),
            DisplayCommand::Mode { mode, .. } => match self.displays.named_mode(mode.as_deref()) {
                None => Some(format!("{} lists no mode {}", self.displays.monitor_output(), mode.as_deref().unwrap_or("of its own size"))),
                Some(shown) if self.displays.shows(shown) => {
                    self.displays.mode_shown(mode);
                    self.display_changed();
                    None
                }
                Some((width, height, hz)) => {
                    let refresh_mhz = (hz * 1000.0).round() as u32;
                    self.displays.change = Some((sid, OutputChange::Mode { width, height, refresh_mhz, req, tag, asked: mode }));
                    return;
                }
            },
            _ => Some("only the monitor's mode and the virtual display can be switched".to_string()),
        };
        self.displays.answers.push((sid, req, tag, refused));
    }

    /// The inventory or the output's size changed: every direct window is told.
    fn display_changed(&mut self) {
        self.displays.generation += 1;
        self.displays.changed = true;
        self.pending_os_geom.extend(self.direct_windows.iter().map(|&(sid, id)| (sid, id, false)));
    }

    fn answer_displays(&mut self, world: &mut World) {
        for (sid, req, tag, refused) in self.displays.answers.drain(..) {
            if let Some(s) = world.session_mut(sid) {
                s.events.direct_display_result(req, tag, refused.is_none(), refused.unwrap_or_default().as_bytes());
            }
        }
    }

    /// Takes the monitor's change of mode one step on. `None`: not there yet. Else the monitor
    /// shows a mode again: the one `asked` names, or with the reason the one before, else the
    /// firmware's.
    fn step_display_mode(&mut self, sid: u32, (width, height, refresh_mhz): (u32, u32, u32), asked: Option<String>) -> Option<Option<String>> {
        let arrived = |st: &mut GpuBridgeState| st.change_display_mode(width, height, refresh_mhz).map(|outcome| outcome.map(|outcome| {
            (outcome, st.screen_mode().map(|(w, h, _)| ((w, h, st.screen_beat_ns()), st.screen_refresh_hz())), st.display_inventory())
        }));
        let wanted = format!("{width}x{height}@{}.{:03}", refresh_mhz / 1000, refresh_mhz % 1000);
        Some(match section(arrived) {
            None | Some(Ok(None)) => return None,
            Some(Ok(Some((outcome, screen, listed)))) => {
                println!("[hal-nv] session {sid}: monitor mode {wanted}: {outcome:?}");
                let before = self.displays.monitor;
                if let Some((screen, refresh_hz)) = screen {
                    self.native_screen = Some(screen);
                    self.displays.monitor = (screen.0, screen.1, refresh_hz);
                }
                if listed.is_some() {
                    self.displays.listed = listed;
                }
                match outcome {
                    ModesetOutcome::Applied(_) => {
                        self.displays.mode_shown(asked);
                        None
                    }
                    ModesetOutcome::Refused(why) => Some(why),
                    ModesetOutcome::RolledBack(_, why) => {
                        if !self.displays.shows(before) {
                            self.displays.mode_asked = self.displays.mode_as_asked();
                            self.displays.mode_failed = Some((asked.unwrap_or(wanted), why.clone()));
                        }
                        Some(why)
                    }
                }
            }
            Some(Err(error)) => {
                println!("[hal-nv] session {sid}: monitor mode {wanted}: {error}");
                Some(error.to_string())
            }
        })
    }

    /// Answers the desktop's requests and takes the change it asked for one step on.
    /// Once the output has its new size, every direct window is told.
    fn step_displays(&mut self, world: &mut World) {
        self.answer_displays(world);
        self.displays.next_step = None;
        if self.recovery.is_lost() { return }
        let (sid, wanted) = match self.displays.change.clone() {
            None => return,
            Some((sid, OutputChange::Mode { width, height, refresh_mhz, req, tag, asked })) => {
                match self.step_display_mode(sid, (width, height, refresh_mhz), asked) {
                    Some(refused) => {
                        self.displays.answers.push((sid, req, tag, refused));
                        self.displays.change = None;
                        self.display_changed();
                        self.answer_displays(world);
                    }
                    None => self.displays.next_step = Some(world.now() + OUTPUT_STEP_NS),
                }
                return;
            }
            Some((sid, OutputChange::Virtual(wanted))) => (sid, wanted),
        };
        let mode = wanted.map_or(OutputMode::Physical, |v| OutputMode::fitting(v.width, v.height, v.refresh_mhz));
        let arrived = |st: &mut GpuBridgeState| st.change_output(mode).map(|done| done.then(|| st.screen_mode().map(|(w, h, _)| ((w, h, st.screen_beat_ns()), st.screen_refresh_hz()))).flatten());
        match section(arrived) {
            None | Some(Ok(None)) => {
                self.displays.next_step = Some(world.now() + OUTPUT_STEP_NS);
                return;
            }
            Some(Ok(Some((screen, refresh_hz)))) => {
                println!("[hal-nv] output {mode:?}: {}x{} every {} ns", screen.0, screen.1, screen.2);
                let vram: Vec<_> = self.sess.iter().map(|(sid, s)| format!("session {sid} {} of {} MiB", s.budget.vram_bytes >> 20, s.budget.quota >> 20)).collect();
                println!("[hal-nv] VRAM in use before it: {}", vram.join(", "));
                self.native_screen = Some(screen);
                self.displays.virtual_display = match mode {
                    OutputMode::Physical => {
                        self.displays.monitor = (screen.0, screen.1, refresh_hz);
                        None
                    }
                    OutputMode::Virtual { w, h, refresh_mhz } => wanted.map(|v| VirtualDisplay { width: w, height: h, refresh_mhz, panels: v.panels }),
                };
            }
            Some(Err(error)) => println!("[hal-nv] session {sid}: output {mode:?}: {error}"),
        }
        self.displays.change = None;
        self.display_changed();
    }

    /// Announces the frames the session asked for, one a refresh of the output. The first one
    /// after a rest comes at once and starts a new cadence.
    fn announce_frames(&mut self, world: &mut World, sid: u32) {
        let Some((_, _, beat_ns)) = self.native_screen else { return };
        let now = world.now();
        let due = |&(asked, _, at): &(u32, Id, u64)| asked == sid && at <= now;
        if !self.frame_asks.iter().any(due) { return }
        if self.next_beat <= now {
            self.next_beat = next_frame_beat(now, self.next_beat, beat_ns, self.last_vblank_ns);
        }
        if let Some(s) = world.session_mut(sid) {
            s.events.set_time(now);
            for &(_, id, _) in self.frame_asks.iter().filter(|ask| due(ask)) {
                s.events.frame_ready(id, self.next_beat);
            }
        }
        self.frame_asks.retain(|ask| !due(ask));
    }

    fn flush_os_geom(&mut self, world: &mut World) {
        let Some((mw, mh, beat_ns)) = self.native_screen else { return };
        if self.pending_os_geom.is_empty() {
            return;
        }
        let (w, h) = (f64::from(mw), f64::from(mh));
        let geom = [0.0f32, 0.0, w as f32, h as f32];
        let refresh_hz = (1_000_000_000.0 / beat_ns as f64) as f32;
        let inventory = self.displays.inventory().pack(1.0);
        for (sid, id, initial) in self.pending_os_geom.drain(..) {
            let root_session = world.session(sid).is_some_and(|s| s.parent == 0);
            if root_session {
                world.window_geom(sid, id, geom, 1.0, window_state::FULLSCREEN);
                world.window_refresh(sid, id, refresh_hz);
                if let Some(s) = world.session_mut(sid) {
                    if initial || self.displays.changed { s.events.direct_displays(id, self.displays.generation, &inventory); }
                    s.events.chrome(id, 0.0, 0.0, 0.0, 0.0, false);
                    s.events.geom(id, 0.0, 0.0, w, h, 1.0, window_state::FULLSCREEN);
                    s.events.display(id, 1.0, refresh_hz);
                    if initial {
                        s.events.focus(id, true);
                        s.events.frame_ready(id, 0);
                    }
                }
            } else {
                self.direct_windows.retain(|&entry| entry != (sid, id));
                if let Some(s) = world.session_mut(sid) {
                    if let Ok(win) = s.windows.get_mut(sid, id) {
                        let g = [
                            if win.val.geom[0].is_nan() { 0.0 } else { win.val.geom[0] },
                            if win.val.geom[1].is_nan() { 0.0 } else { win.val.geom[1] },
                            win.val.geom[2],
                            win.val.geom[3],
                        ];
                        win.val.geom = g;
                        let dpi = s.dpi;
                        win.val.dpi = Some(dpi);
                        s.events.geom(id, f64::from(g[0]), f64::from(g[1]), f64::from(g[2]), f64::from(g[3]), dpi, window_state::RESTORE);
                        if initial {
                            s.events.frame_ready(id, 0);
                        }
                    }
                }
            }
        }
        self.displays.changed = false;
    }

    /// The session's record, made at its first use with the job that opens its channel.
    fn sess_mut(&mut self, sid: u32) -> &mut Sess {
        let epoch = &mut self.epoch;
        self.sess.entry(sid).or_insert_with(|| {
            *epoch += 1;
            let (tag, owner) = ((sid, *epoch), owner_of(sid));
            let mut sess = Sess::new(tag, owner, self.host_soft);
            sess.issue(Job::Open { tag, owner });
            let index = sess.tic.take();
            sess.issue(Job::Store { tag, owner, key: Key::Zero, bytes: Surface3d::blocklinear_bytes(1, 1, SurfaceFormat::Rgba8), tic: Some(TicEntry { index, w: 1, h: 1, format: SurfaceFormat::Rgba8 }) });
            sess.publish();
            sess
        })
    }

    /// Takes the worker's answers, for every session.
    fn take_answers(&mut self, stepping: u32) {
        while let Ok(done) = self.worker.done.try_recv() {
            let tag = done.tag();
            let Some(sess) = self.sess.get_mut(&tag.0).filter(|s| s.tag == tag) else { continue };
            sess.settled += 1;
            match done {
                Done::Open { result: Ok((chid, open)), .. } => {
                    sess.budget.quota = open.quota;
                    sess.opened = Some(open);
                    sess.chid = Some(chid);
                }
                Done::Open { result: Err(errno), .. } => {
                    sess.dead = Some(errno);
                    sess.completions.fail("NVIDIA session failed to open");
                    println!("[hal-nv] session {}: no channel for it ({errno}); its frames are answered and not drawn", tag.0);
                }
                Done::Store { key, bytes, tic, result, pool, .. } => {
                    sess.replace_pool(pool);
                    if result == Err(-ENOMEM) {
                        if sess.waits_for_vram("one of its objects", bytes, Job::Store { tag, owner: sess.owner, key, bytes, tic }) {
                            if tag.0 != stepping {
                                self.ctx.sessions.ring(tag.0, false);
                            }
                            continue;
                        }
                    } else if let Err(errno) = result {
                        println!("[hal-nv] session {}: no VRAM for one of its objects ({errno}); what draws with it is skipped", tag.0);
                    }
                    match key {
                        Key::Zero => sess.zero = Store::of(result),
                        Key::Tex(id) => {
                            if let Some(t) = sess.tex.get_mut(&id) {
                                t.store = Store::of(result);
                                lock(&t.source.state).store = t.store;
                            } else if let Ok((handle, _)) = result {
                                // Asked again, and destroyed before the answer.
                                sess.free(vec![handle], Vec::new(), None);
                            }
                        }
                        Key::Buf(id) => {
                            if let Some(b) = sess.buf.get_mut(&id) {
                                b.store = Store::of(result);
                            } else if let Ok((handle, _)) = result {
                                sess.free(vec![handle], Vec::new(), None);
                            }
                        }
                        Key::Consts(cap) => match result {
                            Ok((handle, ptr)) => {
                                let ring = ConstRing { handle, base: ptr, stride: cap, fences: [0; SWAP_BUFS], next: 0 };
                                if let Some(skipped) = sess.consts_next.replace(ring) {
                                    sess.free(vec![skipped.handle], Vec::new(), None);
                                }
                            }
                            Err(_) => sess.consts_asked = sess.consts_next.as_ref().or(sess.consts.as_ref()).map_or(0, |r| r.stride),
                        },
                        Key::ScreenScratch(id, sw, sh) => {
                            if let Some(w) = sess.win.get_mut(&id).filter(|w| {
                                (w.w, w.h) == (sw, sh) && matches!(w.screen_scratch, Some(Store::Queued | Store::Failed))
                            }) {
                                w.screen_scratch = Some(Store::of(result));
                            } else if let Ok((handle, _)) = result {
                                sess.free(vec![handle], Vec::new(), None);
                            }
                        }
                    }
                }
                Done::Share { key, result, pool, .. } => {
                    sess.replace_pool(pool);
                    if let Some(borrow) = sess.borrowed.get_mut(&key) {
                        borrow.store = Store::of(result);
                    } else if let Ok((handle, _)) = result {
                        sess.issue(Job::Unshare { tag, owner: sess.owner, handle, tic: None });
                    }
                }
                Done::Code { id, result, .. } => {
                    if let Err(errno) = result {
                        println!("[hal-nv] session {}: no VRAM for a pipeline's programs ({errno}); its draws are skipped", tag.0);
                    }
                    if let Some(p) = sess.pipe.get_mut(&id) {
                        p.code = match result {
                            Ok([vs, fs]) => [Store::of(Ok(vs)), Store::of(Ok(fs))],
                            Err(_) => [Store::Failed, Store::Failed],
                        };
                    }
                }
                Done::Swap { window, w, h, result, .. } => {
                    if result == Err(-ENOMEM) {
                        // The chains before it are the first VRAM to give back for it.
                        let old = sess.win.get_mut(&window).filter(|win| (win.w, win.h) == (w, h)).map(|win| std::mem::take(&mut win.old));
                        if let Some(old) = old.filter(|old| !old.is_empty()) {
                            sess.free(Vec::new(), old, None);
                        }
                        let bytes = SWAP_BUFS as u64 * Surface3d::blocklinear_bytes(w, h, SurfaceFormat::Bgra8);
                        if sess.waits_for_vram("a window's swap chain", bytes, Job::Swap { tag, owner: sess.owner, window, w, h }) {
                            if tag.0 != stepping {
                                self.ctx.sessions.ring(tag.0, false);
                            }
                            continue;
                        }
                    } else if let Err(errno) = result {
                        println!("[hal-nv] session {}: no swap chain for a window ({errno}); its frames are answered and not drawn", tag.0);
                    }
                    // A chain for a size the window has left again, or for a window that is
                    // gone, is freed like the ones before it.
                    let old = match sess.win.get_mut(&window).filter(|win| (win.w, win.h) == (w, h) && win.swap.handle().is_none()) {
                        Some(win) => {
                            win.swap = Store::of(result.map(|handle| (handle, GpuPtr(0))));
                            std::mem::take(&mut win.old)
                        }
                        None => result.ok().into_iter().collect(),
                    };
                    if !old.is_empty() {
                        sess.free(Vec::new(), old, None);
                    }
                }
                Done::Free { tic, .. } => {
                    if let Some(index) = tic {
                        sess.tic.retiring.push_back((sess.last_fence, index));
                        sess.tic.reclaim(sess.completed);
                    }
                    for job in sess.vram.freed() {
                        if sess.awaits(&job) {
                            sess.issue(job);
                        }
                    }
                }
                Done::Closed { .. } => {}
            }
            if tag.0 != stepping {
                self.ctx.sessions.ring(tag.0, false);
            }
        }
    }

    fn pointer_motion(&mut self, sid: u32) {
        if self.displays.cursor_flag() != 0 && sid != HOST {
            if let Some((id, position)) = remote_input::take_motion(sid) {
                self.sess_mut(sid).pointer_motion(id, position);
            }
        }
    }

    /// Hands the session's queue to its GPU as far as that goes without waiting.
    fn flush(&mut self, world: &mut World, sid: u32) {
        if self.recovery.is_lost() { return self.abandon(world, sid) }
        while let Some(job) = self.closing.pop_front() {
            if let Err(TrySendError::Full(job)) = self.worker.jobs.try_send(job) {
                self.closing.push_front(job);
                break;
            }
            JOBS_SENT.fetch_add(1, Ordering::Relaxed);
        }
        let Some(sess) = self.sess.get_mut(&sid) else { return };
        let now = world.now();
        let mut want = sess.send_jobs(&self.worker);
        let advanced = section(|st| {
            let advanced = sess.advance(st, world, now);
            st.dispatch_boost();
            self.last_vblank_ns = st.last_vblank_ns();
            advanced
        });
        let handoff = match advanced {
            Some((again, handoff)) => {
                want |= again;
                handoff
            }
            // The worker has the bridge: it tells the session when its job is done.
            None => {
                want = true;
                DEFERRED.fetch_add(1, Ordering::Relaxed);
                None
            }
        };
        if sess.fault.is_some() || sess.dead.is_some() {
            sess.completions.fail("NVIDIA channel stopped");
        } else {
            sess.completions.resolve(sess.completed);
            want |= sess.completions.awaiting_fence();
        }
        want |= sess.send_jobs(&self.worker);
        sess.publish();
        if self.restarts && sess.lost_device() { self.recovery.stopped(now); }
        self.worker.want(sid, want, advanced.is_none());
        exec::free_retired_surfaces(self, world);
        // Wake boot_sid and invoke the first-frame callback outside GPU_BRIDGE.
        if let Some((boot_sid, handoff_ns)) = handoff {
            if boot_sid != 0 {
                self.ctx.sessions.ring(boot_sid, true);
            }
            ON_APP_FIRST_FRAME_ARMED.store(false, Ordering::Release);
            let cb = lock(&ON_APP_FIRST_FRAME).take();
            if let Some(cb) = cb {
                cb(handoff_ns);
            }
        }
    }
}

impl Direct3dChannel {
    fn abandon(&mut self, world: &mut World, sid: u32) {
        if let Some(sess) = self.sess.get_mut(&sid) {
            sess.abandon(world, world.now());
            sess.publish();
        }
        self.worker.want(sid, false, false);
        exec::free_retired_surfaces(self, world);
    }

    /// Tells the sessions about a loss that was just found.
    fn report_loss(&mut self, world: &mut World) {
        if !self.recovery.take_report() { return }
        println!("[hal-nv] the GPU is lost for every session: restart {} is planned", self.recovery.tries() + 1);
        for sid in self.sess.keys().copied().collect::<Vec<_>>() {
            self.abandon(world, sid);
        }
        self.displays.next_step = None;
        if let Some((sid, OutputChange::Mode { req, tag, .. })) =
            self.displays.change.take_if(|(_, change)| matches!(change, OutputChange::Mode { .. }))
        {
            self.displays.answers.push((sid, req, tag, Some("the GPU was lost".into())));
        }
        self.answer_displays(world);
        exec::device_lost(world);
    }

    /// Has the worker boot a lost device once that is due, and brings the sessions back on it.
    fn recover(&mut self, world: &mut World) {
        if let Some(answer) = &self.restart {
            let screen = match answer.try_recv() {
                Err(mpsc::TryRecvError::Empty) => return,
                Err(mpsc::TryRecvError::Disconnected) => Err("the worker stopped".into()),
                Ok(screen) => screen,
            };
            self.restart = None;
            let runs = match screen {
                Ok(screen) => {
                    self.replace_screen(screen);
                    exec::device_reset(self, world)
                }
                Err(error) => {
                    println!("[hal-nv] the GPU did not start again: {error}");
                    false
                }
            };
            self.recovery.finished(world.now(), runs);
            if runs { println!("[hal-nv] the GPU runs again"); }
        }
        if self.recovery.begin(world.now()) {
            let (reply, answer) = mpsc::channel();
            match self.worker.jobs.try_send(Job::Restart { wake: world.session_ids(), reply }) {
                Ok(()) => self.restart = Some(answer),
                Err(_) => self.recovery.finished(world.now(), false),
            }
        }
    }

    /// The monitor is back in the firmware's mode. A virtual display is asked for again.
    fn replace_screen(&mut self, screen: Screen) {
        let old = std::mem::take(&mut self.displays);
        self.native_screen = screen.native;
        self.displays = Displays::new(screen, old.generation);
        self.displays.answers = old.answers;
        self.displays.change = old.change.or_else(|| {
            Some((self.direct_windows.first()?.0, OutputChange::Virtual(Some(old.virtual_display?))))
        });
        (self.next_beat, self.last_vblank_ns) = (0, None);
        self.display_changed();
    }
}

impl exec::DeviceReset for Direct3dChannel {
    /// The new device is up. Each session starts on it with a new channel and nothing else but
    /// its pointer pictures, which are in host memory.
    fn replace_device(&mut self, _world: &mut World) -> Result<(), String> {
        self.closing.clear();
        for (sid, old) in std::mem::take(&mut self.sess) {
            self.sess_mut(sid).cursors = old.cursors;
        }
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

impl Backend for Direct3dChannel {
    fn frame_completion(&mut self, sid: u32, reply: makepad_hal::completion::CompletionReply) {
        if let Some(sess) = self.sess.get_mut(&sid) {
            if sess.fault.is_some() || sess.dead.is_some() {
                return reply.send(Err("NVIDIA channel stopped".into()));
            }
            if !sess.queue.is_empty() || sess.issued != sess.settled || sess.last_fence > sess.completed {
                // A later window frame cannot replace one promised to the reader.
                sess.unsent.clear();
                sess.completions.request(reply);
                sess.push(Op::Completion);
                self.ctx.sessions.ring(sid, false);
                return;
            }
        }
        reply.send(Ok(None));
    }

    fn embedded_surfaces(&self) -> makepad_hal::session::SurfaceSpec {
        EMBEDDED_SURFACES
    }

    fn info(&self) -> HalInfo {
        let mut info = HalInfo {
            session: 0,
            backend: backend_id::NVCHANNEL,
            max_frames_in_flight: EMBEDDED_SURFACES.slots,
            dialect: dialect::SASS,
            flags: info_flags::SHADER_CONST_TABLE,
            formats: 1 << format::RGBA8 | 1 << format::BGRA8 | 1 << format::DEPTH32F | 1 << format::RGBA32F,
            msaa: 1,
            dpi: 1.0,
            max_texture: MAX_SURFACE_DIM,
            max_window: [MAX_SURFACE_DIM, MAX_SURFACE_DIM],
            uniform_align: UNIFORM_ALIGN,
            max_uniform_block: 65_536,
            ..self.device
        };
        #[cfg(feature = "cpu-gop")]
        if nv_bridge::cpu_gop_active() {
            info.device_kind = device_kind::SOFTWARE;
            info.vendor_id = 0;
            info.working_set = 0;
            info.set_device_name("Makepad CPU SASS interpreter");
            return info;
        }
        if let Some((mw, mh, _)) = self.native_screen {
            info.flags |= info_flags::DIRECT_DISPLAY | info_flags::DISPLAY_CLOCK | self.displays.cursor_flag();
            info.max_window = [mw, mh];
        }
        if self.restarts { info.flags |= info_flags::DEVICE_RESET; }
        info
    }

    fn host_gpu(&mut self) -> Option<&mut dyn Gpu> {
        self.budget_session = HOST;
        Some(self)
    }

    fn work_ahead(&mut self, _world: &World, sid: u32, _view: &CmdView) -> Option<Box<dyn FnOnce() + Send>> {
        let b = &mut self.sess.get_mut(&sid)?.budget;
        if b.charged() <= b.host_soft { return None }
        b.slowed_batches += 1;
        let (used, soft, log) = (b.host_bytes.clone(), b.host_soft, b.last_log.clone());
        let private = match &self.private_hal {
            Some(weak) => Some(weak.upgrade()?),
            None => None,
        };
        let progress = self.progress.clone();
        Some(Box::new(move || {
            let hal = match &private {
                Some(hal) => hal.as_ref(),
                None => makepad_hal::Hal::global(),
            };
            // A submitter can be the session's only pump. Step its queues, leaving every
            // event for the application's own event buffer, then wait outside Hal.state.
            let mut out = EventBuf { session: sid, events: std::ptr::null_mut(), cap: 0, arena: std::ptr::null_mut(), arena_cap: 0, arena_len: 0 };
            while used.load(Ordering::Acquire) > soft {
                let seen = progress.load(Ordering::Acquire);
                let now = std::time::Instant::now();
                {
                    let mut last = lock(&log);
                    if last.is_none_or(|t| now.duration_since(t).as_secs() >= 1) {
                        println!("[hal-nv] session {sid}: {} queued host bytes, soft budget {soft}", used.load(Ordering::Acquire));
                        *last = Some(now);
                    }
                }
                hal.pump(0, &mut out);
                hal.wait_until(std::time::Duration::from_secs(1), |_| used.load(Ordering::Acquire) <= soft || progress.load(Ordering::Acquire) != seen);
            }
        }))
    }

    fn submit(&mut self, world: &mut World, sid: u32, view: &CmdView) {
        self.budget_session = sid;
        self.pointer_motion(sid);
        exec::submit(self, world, sid, view);
        self.step_displays(world);
        self.flush_os_geom(world);
        if sid != HOST { self.flush(world, HOST); }
        self.flush(world, sid);
        self.report_loss(world);
    }

    fn step(&mut self, world: &mut World, sid: u32) {
        self.pointer_motion(sid);
        exec::step_timers(world, sid);
        self.recover(world);
        self.take_answers(sid);
        self.step_displays(world);
        self.flush_os_geom(world);
        if sid != HOST { self.flush(world, HOST); }
        self.flush(world, sid);
        self.report_loss(world);
        self.announce_frames(world, sid);
    }

    fn next_due(&self, world: &World, sid: u32) -> Option<u64> {
        let step = self.displays.next_step.filter(|_| self.displays.change.as_ref().is_some_and(|(asked, _)| *asked == sid));
        exec::next_timer(world, sid).into_iter().chain(self.sess.get(&sid).and_then(|s| s.next_display_tick)).chain(step)
            .chain(self.frame_asks.iter().filter(|ask| ask.0 == sid).map(|ask| ask.2)).chain(self.recovery.due()).min()
    }

    fn begin_window_read(&mut self, world: &mut World, sid: u32, window: Option<Id>) -> Option<WindowRead> {
        let s = world.session(sid)?;
        let target = window.or_else(|| s.windows.iter_of(sid).next().map(|(id, _)| id))?;
        let sess = self.sess.get_mut(&sid)?;
        if sess.fault.is_some() || sess.dead.is_some() { return None }
        let source = sess.window_source(s, target)?;
        Some(WindowRead::Pending(sess.read_front(&self.worker, source)))
    }

    fn session_closed(&mut self, world: &mut World, sid: u32) {
        remote_input::closed(sid, None);
        self.direct_windows.retain(|&(s, _)| s != sid);
        self.pending_os_geom.retain(|&(s, _, _)| s != sid);
        self.frame_asks.retain(|&(s, _, _)| s != sid);
        let _ = BOOT_SPLASH_SESSION.compare_exchange(sid, 0, Ordering::AcqRel, Ordering::Acquire);
        exec::free_session(world, sid);
        self.worker.want(sid, false, false);
        lock(&INFO).remove(&sid);
        // Everything it holds goes with its channel, in one job after those it already sent.
        // Jobs it had not sent yet made nothing.
        if let Some(mut sess) = self.sess.remove(&sid) {
            sess.completions.fail("NVIDIA session closed");
            sess.budget.host_bytes.store(0, Ordering::Release);
            self.closing.push_back(Job::Close { tag: sess.tag, owner: sess.owner });
        }
        // Its windows' textures are let go by the sessions that sample them, after their frames.
        for b in self.sess.values_mut() {
            let keys: Vec<(u32, Id)> = b.borrowed.keys().filter(|key| key.0 == sid).copied().collect();
            if keys.is_empty() { continue }
            keys.into_iter().for_each(|key| b.push(Op::Unshare(key)));
            self.ctx.sessions.ring(b.tag.0, false);
        }
        self.flush(world, sid);
    }

    fn before_exit(&mut self) {
        for (_, mut sess) in std::mem::take(&mut self.sess) {
            sess.completions.fail("NVIDIA backend stopped");
            sess.budget.host_bytes.store(0, Ordering::Release);
            self.closing.push_back(Job::Close { tag: sess.tag, owner: sess.owner });
        }
        for job in self.closing.drain(..).chain([Job::Stop]) {
            if self.worker.jobs.send(job).is_err() {
                break;
            }
        }
        if let Some(thread) = self.worker.thread.take() {
            makepad_hal::may_wait();
            let _ = thread.join();
        }
        if let Some(interrupt) = self.worker.interrupt.take() {
            makepad_hal::may_wait();
            let _ = interrupt.join();
        }
    }
}

impl Gpu for Direct3dChannel {
    fn gpu_budget(&self) -> Option<(u64, u64)> {
        let sid = self.budget_session;
        let host = sid == HOST;
        let measured = section(|st| st.hal_budget(owner_of(sid)).unwrap_or_else(|| (st.hal_quota(host), 0)));
        measured.or_else(|| self.sess.get(&sid).filter(|s| s.budget.quota != 0).map(|s| (s.budget.quota, s.budget.vram_bytes)))
            .or(Some((self.initial_quota[usize::from(host)], 0)))
    }

    fn texture_create(&mut self, s: &mut Session, id: Id, t: &mut TextureObj) -> Result<(), String> {
        let format = match t.format {
            format::RGBA8 => SurfaceFormat::Rgba8,
            format::BGRA8 => SurfaceFormat::Bgra8,
            format::RGBA16F => SurfaceFormat::Rgba16F,
            format::RGBA32F => SurfaceFormat::Rgba32F,
            format::DEPTH32F => SurfaceFormat::Depth32F,
            other => return Err(format!("unsupported NVIDIA texture format {other}")),
        };
        if t.w == 0 || t.h == 0 || t.w > MAX_SURFACE_DIM || t.h > MAX_SURFACE_DIM {
            return Err(format!("a {}x{} texture: no size, or past {MAX_SURFACE_DIM} texels", t.w, t.h));
        }
        if t.depth > 1 || t.mips > 1 || t.usage & (usage::ARRAY | usage::VOLUME | usage::STORAGE | usage::SHARED) != 0 {
            return Err("a texture with layers, mips, storage use or sharing: not on this backend yet".into());
        }
        let sampled = t.usage & usage::SAMPLED != 0;
        if format == SurfaceFormat::Rgba32F && (!sampled || t.usage & usage::RENDER_TARGET != 0) {
            return Err("RGBA32F requires a sampled-only texture".into());
        }
        #[cfg(feature = "cpu-gop")]
        let software = nv_bridge::cpu_gop_active();
        #[cfg(not(feature = "cpu-gop"))]
        let software = false;
        if format.is_depth() && sampled && !software {
            return Err("a sampled depth texture: not on this backend yet".into());
        }
        let bytes = Surface3d::blocklinear_bytes(t.w, t.h, format);
        t.bytes = bytes;
        let sess = self.sess_mut(s.id);
        let (tag, owner) = (sess.tag, sess.owner);
        let index = sampled.then(|| sess.tic.take());
        sess.issue(Job::Store { tag, owner, key: Key::Tex(id), bytes, tic: index.map(|index| TicEntry { index, w: t.w, h: t.h, format }) });
        // `frame` makes a child window's targets, but a device reset makes them all here. Their
        // ids are of the lent range, which no app creates in.
        let window = id.index >= LENT_BASE;
        let source = Arc::new(AtlasSource { w: t.w, h: t.h, format, window, state: Mutex::new(AtlasState::new(Store::Queued, 0)) });
        sess.tex.insert(id, Tex { source, retiring: false, store: Store::Queued, tic: index });
        Ok(())
    }

    fn texture_update(&mut self, s: &mut Session, id: Id, _t: &TextureObj, mip: u16, rect: [u32; 4], _layer: u32, data: &[u8]) {
        let sess = self.sess_mut(s.id);
        let Some(t) = sess.tex.get(&id) else { return };
        let [x, y, w, h] = rect;
        // The rectangle is checked inside the texture before any size is made from it.
        let image = &t.source;
        let bpp = image.format.bytes_per_texel();
        let Some(len) = texture_rect_bytes(x, y, w, h, image.w, image.h, bpp, data.len()).filter(|_| !image.format.is_depth() && mip == 0) else {
            s.bad();
            return;
        };
        let bytes = sess.spares.copy(&data[..len]);
        let update = {
            let mut state = lock(&t.source.state);
            state.recorded += 1;
            state.recorded
        };
        sess.push(Op::UploadRect { dst: id, x, y, row_bytes: w * bpp, rows: h, bytes, sent_rows: 0, update });
    }

    fn texture_destroy(&mut self, sid: u32, id: Id) {
        let Some(t) = self.sess.get_mut(&sid).and_then(|s| s.tex.get_mut(&id)) else { return };
        t.retiring = true;
        // Sessions that sample it (the HOST's atlas, a child's window) let it go after the
        // frames they have queued with it.
        for b in self.sess.values_mut().filter(|s| s.borrowed.contains_key(&(sid, id))) {
            b.push(Op::Unshare((sid, id)));
            self.ctx.sessions.ring(b.tag.0, false);
        }
        self.sess_mut(sid).push(Op::Drop(Dst::Tex(id)));
    }

    fn texture_readback(&mut self, s: &mut Session, _id: Id, req: u32, rect: [u32; 4]) {
        s.events.readback(req, readback::FAILED, rect, None);
    }

    fn texture_share(&mut self, s: &mut Session, id: Id) {
        // No surface another process could open: handle 0.
        s.events.texture_shared(id, 0);
    }

    fn texture_import(&mut self, _s: &mut Session, _id: Id, _handle: u64, _kind: u32) -> Option<TextureObj> {
        None
    }

    fn buffer_create(&mut self, s: &mut Session, id: Id, b: &mut BufferObj) -> Result<(), String> {
        let sess = self.sess_mut(s.id);
        match b.kind & buffer_kind::KIND_MASK {
            buffer_kind::UNIFORM => {
                let len = usize::try_from(b.size).map_err(|_| "a uniform buffer past the address space")?;
                let mut cpu = Vec::new();
                cpu.try_reserve_exact(len).map_err(|err| err.to_string())?;
                cpu.resize(len, 0);
                sess.buf.insert(id, Buf { size: b.size, store: Store::Failed, cpu: Some(cpu) });
            }
            buffer_kind::INSTANCE | buffer_kind::VERTEX | buffer_kind::INDEX => {
                let (tag, owner) = (sess.tag, sess.owner);
                // An empty buffer has no storage; a draw with it is skipped.
                match b.size {
                    0 => drop(sess.buf.insert(id, Buf { size: 0, store: Store::Failed, cpu: None })),
                    bytes => {
                        sess.issue(Job::Store { tag, owner, key: Key::Buf(id), bytes, tic: None });
                        sess.buf.insert(id, Buf { size: bytes, store: Store::Queued, cpu: None });
                    }
                }
            }
            other => return Err(format!("buffer kind {other}: this backend has vertex, index, instance and uniform buffers")),
        }
        Ok(())
    }

    fn buffer_update_parts(&mut self, s: &mut Session, id: Id, _b: &mut BufferObj, parts: BufferParts<'_>) {
        let sess = self.sess_mut(s.id);
        // SAFETY: called inside the `hal_submit` call that lent the parts.
        for (off, data) in unsafe { parts.iter() } {
            let Some(buf) = sess.buf.get_mut(&id) else { return };
            if off.checked_add(data.len() as u64).is_none_or(|end| end > buf.size) {
                s.bad();
                continue;
            }
            match buf.cpu.as_mut() {
                Some(cpu) => cpu[off as usize..off as usize + data.len()].copy_from_slice(data),
                None if data.is_empty() => {}
                None => {
                    let bytes = sess.spares.copy(data);
                    sess.push(Op::Upload { dst: id, at: off, bytes, sent: 0 });
                }
            }
        }
    }

    fn buffer_destroy(&mut self, sid: u32, id: Id) {
        self.sess_mut(sid).push(Op::Drop(Dst::Buf(id)));
    }

    fn buffer_evictable(&mut self, _sid: u32, _id: Id) {}

    fn pipeline_create(&mut self, s: &mut Session, id: Id, dialect: u32, blob: &PipelineBlob, attr: Attr) -> PipeStatus {
        if dialect != dialect::SASS {
            return PipeStatus::Unsupported("this backend takes SASS draw containers");
        }
        // The loader's checks are the gate: a container it refuses never reaches the GPU. It
        // checks the header and the block, uniform, texture handle and size words of bank 0;
        // each program's header, register count and code, which must end in an unguarded EXIT
        // with every branch and reconvergence target inside it; and the attribute words.
        let bin = match decode_draw(blob.code) {
            Ok(bin) => bin,
            Err(err) => return PipeStatus::Failed(format!("not a draw container this GPU takes: {err}")),
        };
        let sess = self.sess_mut(s.id);
        let (tag, owner) = (sess.tag, sess.owner);
        sess.issue(Job::Code { tag, owner, id, images: [bin.vertex.image(), bin.fragment.image()] });
        let (copies, attrs) = (bin.bank_copies(), bin.vertex_attrs());
        sess.pipe.insert(id, Pipe { bin, copies, attrs, label: attr.label, blend: blob.desc.blend, refused_linear_float: false, code: [Store::Queued, Store::Queued] });
        PipeStatus::Ready
    }

    fn pipeline_destroy(&mut self, sid: u32, id: Id) -> bool {
        self.sess_mut(sid).push(Op::Drop(Dst::Pipe(id)));
        false
    }

    /// Copies the packet: every pass, every draw with its constant bank filled from the
    /// frame's uniform blocks, every run of instance rows. O(draws + runs + uniform bytes).
    fn frame(&mut self, s: &mut Session, sid: u32, target: Id, kind: u32, packet: u32, view: &CmdView, now: u64) -> Option<SubmittedFrame> {
        if self.recovery.is_lost() { return None }
        let Some(p) = view.frames.get(packet as usize) else {
            s.stats.bad_args += 1;
            return None;
        };
        let slice = |r: Range, len: usize| {
            let a = r.off as usize;
            a.checked_add(r.len as usize).filter(|e| *e <= len).map(|e| a..e)
        };
        let (Some(pr), Some(_)) = (slice(p.passes, view.passes.len()), slice(p.draws, view.draws.len())) else {
            s.stats.bad_args += 1;
            return None;
        };
        let Some(stream) = exec::packet_uniforms(view, p) else {
            s.bad();
            return None;
        };
        let frame = p.frame;
        s.frame = frame;
        // A pick pass and a badge layer are answered, not drawn.
        let draws_window = kind & !(target::CAPTURE | target::SNAPSHOT) == target::WINDOW;
        let size = self.native_screen.filter(|_| self.direct_windows.contains(&(sid, target)))
            .map(|(w, h, _)| (w, h))
            .or_else(|| s.windows.get(sid, target).ok().map(|w| (w.val.geom[2].round().max(0.0) as u32, w.val.geom[3].round().max(0.0) as u32)));
        // Resolve aliases while both tables are accessible: the HOST's atlas, or a child's window.
        // Frame records retain the source's generation, so a later alias change cannot redirect
        // a queued draw.
        let mut sources = FastMap::default();
        for d in &view.draws[slice(p.draws, view.draws.len())?] {
            for alias in buffers::read_ids(view.arena, d.tex) {
                if let exec::LentState::Lent(r) = exec::lent_state(s, sid, alias) {
                    if let Some(t) = self.sess.get(&r.child).and_then(|c| c.tex.get(&r.tex)).filter(|t| !t.retiring && t.tic.is_some()) {
                        sources.insert(alias, ((r.child, r.tex), t.source.clone()));
                    }
                }
            }
        }
        // World selects a back slot before frame recording and retires old
        // generations after the parent stops sampling them.
        let lent = s.windows.get(sid, target).ok().and_then(|w| w.val.embedded).filter(|_| draws_window)
            .and_then(|em| s.textures.get(sid, em.tex).ok().map(|t| (em.tex, t.val.w, t.val.h)));
        let sess = self.sess_mut(sid);
        let mut rec = FrameRec { pending_samples: Vec::new(), borrows: Vec::new(), target, kind, frame, window: false, lent: None, passes: Vec::new(), draws: Vec::new(), ranges: Vec::new(), consts: Vec::new() };
        for pass in &view.passes[pr] {
            if pass.kind != pass_kind::DRAW {
                continue;
            }
            let Some(pass_block) = exec::uniform_slice(stream, pass.uniforms, UNIFORM_ALIGN) else {
                s.bad();
                continue;
            };
            let window_pass = pass.color.iter().all(Id::is_none);
            if window_pass && !draws_window {
                continue;
            }
            if window_pass && s.parent != HOST && lent.is_none() {
                // A missing child surface cannot turn into a display swap.
                s.bad();
                continue;
            }
            // An offscreen colour-only pass with no stored results has no
            // observable effects. Immediate rendering stores all live targets.
            if !window_pass && pass.depth.is_none() && pass.color.iter().enumerate().all(|(i, id)|
                id.is_none() || !exec::color_kept(pass, i, pass.load[i])) {
                continue;
            }
            s.stats.passes += 1;
            for id in pass.color.iter().chain([&pass.depth]).filter(|id| !id.is_none()) {
                if sess.tex.contains_key(id) {
                    s.ledger.touch(Kind::Texture, id.index, id.gen, frame, now);
                } else {
                    s.stale();
                }
            }
            rec.window |= window_pass;
            let Some(dr) = slice(pass.draws, view.draws.len()) else {
                s.stats.bad_args += 1;
                continue;
            };
            let first = rec.draws.len();
            'draw: for d in &view.draws[dr] {
                let blocks = [uniform_slot::DRAW_CALL, uniform_slot::DRAW_LIST, uniform_slot::DYN, uniform_slot::SCOPE].map(|k| exec::uniform_slice(stream, d.uniforms[k], UNIFORM_ALIGN));
                let ([Some(call), Some(list), Some(own), Some(scope)], Some(_)) = (blocks, Draw::cull_mode(d.flags)) else {
                    s.bad();
                    s.stats.skipped_draws += 1;
                    continue;
                };
                let Some(pipe) = sess.pipe.get_mut(&d.pipeline).filter(|_| d.storage_buffers.len == 0) else {
                    s.stats.skipped_draws += 1;
                    s.stale();
                    continue;
                };
                let mut from: [&[u8]; block::COUNT] = [&[]; block::COUNT];
                from[usize::from(block::PASS)] = pass_block;
                from[usize::from(block::DRAW_CALL)] = call;
                from[usize::from(block::DRAW_LIST)] = list;
                from[usize::from(block::DYN)] = own;
                from[usize::from(block::SCOPE)] = scope;
                for (k, id) in d.ubufs.iter().enumerate() {
                    if let Some(cpu) = sess.buf.get(id).and_then(|b| b.cpu.as_deref()) {
                        from[usize::from(block::UBUF0) + k] = cpu;
                    }
                }
                // Each texture the programs read: its header's index with its sampler's.
                let mut ids = buffers::read_ids(view.arena, d.tex);
                // Their sizes as they are now, so a grown texture is current on its next draw.
                let DrawScratch { handles, sizes, bank } = &mut sess.draw;
                handles.clear();
                sizes.clear();
                let pending = rec.pending_samples.len();
                let before_borrows = rec.borrows.len();
                for group in pipe.bin.texture_groups() {
                    let id = ids.next().unwrap_or(Id::NONE);
                    let binding = match exec::lent_state(s, sid, id) {
                        // A source not made yet (a child's window before its first frame) reads as zero.
                        exec::LentState::Lent(_) => sources.get(&id).map(|(key, src)| {
                            let b = sess.borrowed.entry(*key).or_insert_with(|| Borrow { source: src.clone(), store: Store::Queued, tic: Some(sess.tic.take()), attempt: None });
                            let update = lock(&src.state).recorded;
                            let i = rec.borrows.iter().position(|b| b.key == *key).unwrap_or_else(|| {
                                rec.borrows.push(FrameBorrow { key: *key, update, tried: false, ready: false });
                                rec.borrows.len() - 1
                            });
                            rec.pending_samples.push(Sample::Borrow(i));
                            (b.tic.unwrap_or(0), src.w, src.h, src.format)
                        }),
                        exec::LentState::Own => match sess.tex.get(&id).filter(|t| !t.retiring) {
                            Some(t) if matches!(t.store, Store::Failed) => break,
                            Some(t) => t.tic.map(|index| {
                                if matches!(t.store, Store::Queued) { rec.pending_samples.push(Sample::Local(id)); }
                                (index, t.source.w, t.source.h, t.source.format)
                            }),
                            None => None,
                        },
                        exec::LentState::Dead => None,
                    };
                    let (index, w, h, format) = binding.unwrap_or((0, 1, 1, SurfaceFormat::Rgba8));
                    if index == 0 {
                        match sess.zero {
                            Store::Failed => break,
                            Store::Queued => rec.pending_samples.push(Sample::Local(Id::NONE)),
                            Store::Ready { .. } => {}
                        }
                    } else if format.is_depth() != group[0].compare {
                        // The model reads comparison views in the block-linear depth layout.
                        // Never let a colour texture's shorter allocation stand in for one.
                        rec.pending_samples.truncate(pending);
                        rec.borrows.truncate(before_borrows);
                        s.bad();
                        s.stats.skipped_draws += 1;
                        continue 'draw;
                    }
                    if format == SurfaceFormat::Rgba32F && group.iter().any(|slot| slot.filter != TscFilter::Point) {
                        if !pipe.refused_linear_float {
                            pipe.refused_linear_float = true;
                            let label = s.strings.get(&pipe.label).map_or("unlabelled", String::as_str);
                            println!("[hal-nv] session {sid} pipeline {label} {:?}, sampler {}: RGBA32F with linear filtering refused", d.pipeline, group[0].name);
                        }
                        rec.pending_samples.truncate(pending);
                        rec.borrows.truncate(before_borrows);
                        s.bad();
                        s.stats.skipped_draws += 1;
                        continue 'draw;
                    }
                    for slot in group {
                        sizes.push([w as f32, h as f32]);
                        handles.push(tic::handle(index, sampler_index(slot.filter, slot.address)));
                    }
                }
                if handles.len() != pipe.bin.textures.len() || pipe.bin.pack_bank_into(&pipe.copies, &from, handles, sizes, bank).is_err() {
                    rec.pending_samples.truncate(pending);
                    rec.borrows.truncate(before_borrows);
                    s.stats.skipped_draws += 1;
                    s.stale();
                    continue;
                }
                // Every run inside its buffers, or the draw is skipped: the GPU would read past
                // them. A buffer not there is the encoder's to skip.
                let runs = rec.ranges.len();
                rec.ranges.extend(buffers::read_pairs(view.arena, d.inst_ranges));
                let size = |id: &Id| sess.buf.get(id).map(|b| b.size);
                let ib = match d.ib.is_none() {
                    true => Some(None),
                    false => size(&d.ib).map(|bytes| Some((bytes, if d.flags & Draw::INDEX_U32 != 0 { 4 } else { 2 }))),
                };
                let inst = match pipe.bin.instance_words {
                    0 => Some(None),
                    _ => size(&d.inst.id).map(|bytes| Some((bytes, pipe.bin.instance_stride()))),
                };
                if let (Some(vb), Some(ib), Some(inst)) = (size(&d.vb), ib, inst) {
                    let bounds = DrawBounds::of(vb, pipe.bin.geometry_stride(), ib, inst);
                    if let Err(cause) = checked_runs(d.inst.off, d.inst.count, &rec.ranges[runs..], d.index, &bounds) {
                        rec.ranges.truncate(runs);
                        rec.pending_samples.truncate(pending);
                        rec.borrows.truncate(before_borrows);
                        s.bad();
                        s.stats.skipped_draws += 1;
                        let bit = 1u8 << cause as u8;
                        if sess.said_bounds & bit == 0 {
                            sess.said_bounds |= bit;
                            let what = match cause {
                                DrawBoundsCause::InstanceRows => "instance rows",
                                DrawBoundsCause::Indices => "indices",
                                DrawBoundsCause::Vertices => "vertices",
                            };
                            println!("[hal-nv] session {}: a draw past its buffer's {what} was skipped (said once)", sess.tag.0);
                        }
                        continue;
                    }
                }
                s.stats.draws += 1;
                s.ledger.touch(Kind::Pipeline, d.pipeline.index, d.pipeline.gen, frame, now);
                for id in [d.vb, d.ib, d.inst.id].into_iter().chain(d.ubufs).filter(|id| !id.is_none() && sess.buf.contains_key(id)) {
                    s.ledger.touch(Kind::Buffer, id.index, id.gen, frame, now);
                }
                for id in buffers::read_ids(view.arena, d.tex).filter(|id| sess.tex.contains_key(id)) {
                    s.ledger.touch(Kind::Texture, id.index, id.gen, frame, now);
                }
                let at = rec.consts.len().next_multiple_of(BANK_ALIGN);
                if !bank.is_empty() {
                    rec.consts.resize(at, 0);
                    rec.consts.extend_from_slice(bank);
                }
                rec.draws.push(DrawRec { pending_samples: (pending, rec.pending_samples.len()), pipeline: d.pipeline, vb: d.vb, ib: d.ib, index: d.index, inst: d.inst, ranges: (runs, rec.ranges.len()), bank: (at, bank.len()), scissor: d.scissor, flags: d.flags });
            }
            rec.passes.push(PassRec { color: pass.color, depth: pass.depth, load: pass.load, clear: pass.clear, clear_depth: pass.clear_depth, viewport: pass.viewport, draws: (first, rec.draws.len()) });
        }
        s.stats.frames += 1;
        let (tag, owner) = (sess.tag, sess.owner);
        if let (true, Some((tex, w, h))) = (rec.window, lent) {
            if !sess.tex.contains_key(&tex) {
                let index = sess.tic.take();
                let format = SurfaceFormat::Bgra8;
                let bytes = Surface3d::blocklinear_bytes(w, h, format);
                sess.issue(Job::Store { tag, owner, key: Key::Tex(tex), bytes, tic: Some(TicEntry { index, w, h, format }) });
                let source = Arc::new(AtlasSource { w, h, format, window: true, state: Mutex::new(AtlasState::new(Store::Queued, 0)) });
                sess.tex.insert(tex, Tex { source, retiring: false, store: Store::Queued, tic: Some(index) });
            }
            rec.lent = Some(tex);
        } else if let (true, Some((w, h))) = (rec.window, size) {
            // The window's swap chain, made at its first frame and again when its size changed.
            if !sess.win.get(&target).is_some_and(|win| (win.w, win.h) == (w, h)) {
                if sess.pending_handoff == Some(target) {
                    sess.pending_handoff = None;
                }
                let prev = sess.win.remove(&target);
                let mut old = Vec::new();
                let mut old_scratches = Vec::new();
                if let Some(win) = prev {
                    old.extend(win.old);
                    old.extend(win.swap.handle());
                    old_scratches.extend(win.screen_scratch.and_then(|s| s.handle()));
                }
                old.dedup();
                if !old_scratches.is_empty() {
                    sess.free(old_scratches, Vec::new(), None);
                }
                sess.issue(Job::Swap { tag, owner, window: target, w, h });
                let screen_scratch = if let Some(Some(bytes)) = section(|st| {
                    let (handoff, (mw, mh, fmt)) = Sess::screen_handoff(st, s)?;
                    handoff.matches(s, target, (w, h), (mw, mh)).then(|| Surface3d::blocklinear_bytes(mw, mh, fmt))
                }) {
                    sess.issue(Job::Store { tag, owner, key: Key::ScreenScratch(target, w, h), bytes, tic: None });
                    Some(Store::Queued)
                } else {
                    None
                };
                sess.win.insert(target, Win { w, h, swap: Store::Queued, screen_scratch, old, presented: 0 });
            }
        }
        let need = rec.consts.len() as u64;
        if need > sess.consts_asked {
            // Divide the buddy block into aligned slots before asking for the next size.
            let bytes = (need.max(CONSTS_FIRST).next_multiple_of(BANK_ALIGN as u64) * SWAP_BUFS as u64).next_power_of_two();
            let cap = (bytes / SWAP_BUFS as u64) & !(BANK_ALIGN as u64 - 1);
            sess.consts_asked = cap;
            sess.issue(Job::Store { tag, owner, key: Key::Consts(cap), bytes, tic: None });
        }
        let window = rec.window;
        sess.push(Op::Frame(Box::new(rec)));
        Some(SubmittedFrame { deps: Vec::new(), window })
    }

    fn snapshot(&mut self, s: &mut Session, window: Id, req: u32) {
        let g = s.windows.get(s.id, window).map_or([0.0; 4], |e| e.val.geom);
        s.events.readback(req, readback::FAILED, [0, 0, g[2] as u32, g[3] as u32], None);
    }

    fn window_closed(&mut self, sid: u32, id: Id) {
        remote_input::closed(sid, Some(id));
        self.direct_windows.retain(|&entry| entry != (sid, id));
        self.pending_os_geom.retain(|&(s, w, _)| (s, w) != (sid, id));
        self.frame_asks.retain(|&(s, w, _)| (s, w) != (sid, id));
        self.sess_mut(sid).push(Op::Drop(Dst::Win(id)));
    }

    fn os(&mut self, sid: u32, cmd: exec::OsCmd) -> bool {
        if self.native_screen.is_none() || sid == HOST {
            return false;
        }
        match cmd {
            exec::OsCmd::WindowCreate { id, kind, parent, .. }
                if parent.is_none() && matches!(kind & 0xff, window_kind::NORMAL | window_kind::CHROMELESS) =>
            {
                if !self.direct_windows.contains(&(sid, id)) {
                    self.direct_windows.push((sid, id));
                }
                self.pending_os_geom.push((sid, id, true));
                true
            }
            exec::OsCmd::CursorImage { id, .. } | exec::OsCmd::CursorMove { id, .. }
                if self.displays.cursor_flag() != 0 && self.direct_windows.contains(&(sid, id)) => self.sess_mut(sid).cursor_command(cmd),
            exec::OsCmd::WindowGeom { id, .. } if self.direct_windows.contains(&(sid, id)) => {
                self.pending_os_geom.push((sid, id, false));
                true
            }
            exec::OsCmd::DirectDisplay { req, command } => {
                self.display_command(sid, req, command);
                true
            }
            exec::OsCmd::FrameRequest { id } => {
                if !self.frame_asks.iter().any(|&(s, w, _)| (s, w) == (sid, id)) {
                    self.frame_asks.push((sid, id, self.next_beat));
                }
                true
            }
            _ => false,
        }
    }
}

// These gates run in the image with the same bridge, IRQ and owner scheduler as the backend.
#[cfg(feature = "selftest")]
pub(crate) use gates::{check_worker, checked_op, hal_nv_resolve_blend_matrix_and_additive_boot_handoff};

#[cfg(feature = "selftest")]
mod gates {
use super::*;

pub(crate) fn checked_op(name: &str, op: HalOp) -> Result<HalOut, String> {
    let tx = nv_bridge::transport().ok_or("gate has no GPU transport")?;
    let mut task = HalTask::new(op);
    loop {
        let (snapshot, wait) = {
            let mut guard = nv_bridge::bridge();
            let st = guard.as_mut().ok_or("gate has no GPU bridge")?;
            let snapshot = tx.fence_snapshot(st.fence_irq()).map_err(|e| format!("{name}: {e}"))?;
            let before = st.fence_waits();
            let step = st.hal_step(&mut task);
            crate::ensure(before == st.fence_waits(), || format!("{name} waited with the bridge locked"))?;
            match step.map_err(|e| format!("{name}: {e}"))? {
                Step::Done(out) => return Ok(out),
                Step::Wait(w) if !matches!(st.wait_reached(&w), Ok(false)) => continue,
                Step::Wait(w) => (snapshot, w),
            }
        };
        let left = wait.deadline_ms.saturating_sub(tx.monotonic_ns() / 1_000_000);
        if left > 0 {
            let _ = tx.wait_fence_event(snapshot, left.min(u64::from(u32::MAX)) as u32);
        }
    }
}

fn embedded_child_submissions(owner: u64, reader: u64) -> Result<(), String> {
    let mut world = World::new();
    world.surfaces = EMBEDDED_SURFACES;
    let parent = world.open_session(1, 0, true, 1.0);
    let child = world.open_session(2, parent, false, 1.0);
    let win = Id::new(0, 1);
    world.create_embedded(child, win, window_kind::NORMAL, Id::NONE, [0., 0., 32., 16.], 0).ok_or("no embedded window")?;
    let front = world.embedded_target(child, win, 1, 0).ok_or("no first surface")?;
    world.frame_done(child, win, target::WINDOW, 1, 0, 0, [0.; 2]);
    let second = world.embedded_target(child, win, 2, 0).ok_or("no second surface")?;
    let third = world.embedded_target(child, win, 3, 0).ok_or("no third surface")?;
    let shown = world.session(child).unwrap().windows.get(child, win).unwrap().val.embedded.unwrap().front;
    crate::ensure(front == shown && second != front && third != front && second != third
        && world.take_retired_surfaces().is_empty(), || "drawing into the parent's front or retiring a live slot".into())?;
    let mut sess = Sess::new((child, 1), owner, 0);
    let format = SurfaceFormat::Bgra8;
    let bytes = Surface3d::blocklinear_bytes(32, 16, format);
    let mut handles = Vec::new();
    for tex in [front, second, third] {
        let HalOut::Alloc(handle, ptr) = checked_op("child slot", HalOp::Alloc { owner, bytes, kind: AllocKind::SampledTexture })? else {
            return Err("missing child surface".into());
        };
        handles.push(handle);
        let store = Store::Ready { handle, ptr };
        let source = Arc::new(AtlasSource { w: 32, h: 16, format, window: true, state: Mutex::new(AtlasState::new(store, 0)) });
        sess.tex.insert(tex, Tex { source, retiring: false, store, tic: None });
    }
    // Hold the first slot through both submissions on a separate reader.
    let handle = handles[0].into();
    checked_op("sample child front", HalOp::Share { owner: reader, from: owner, handle })?;
    lock(&sess.tex[&front].source.state).used.read(reader, None);
    for (frame, tex) in [(2, second), (3, third)] {
        let rgba = if frame == 2 { [1., 0., 0., 1.] } else { [0., 0., 1., 1.] };
        let pass = PassRec { color: [Id::NONE; 4], depth: Id::NONE, load: [pass_load::CLEAR; 5], clear: [rgba; 4],
            clear_depth: 1.0, viewport: [0.0, 0.0, 32.0, 16.0], draws: (0, 0) };
        sess.push(Op::Frame(Box::new(FrameRec { target: win, kind: target::WINDOW, frame, window: true, lent: Some(tex), passes: vec![pass],
            draws: Vec::new(), pending_samples: Vec::new(), borrows: Vec::new(), ranges: Vec::new(), consts: Vec::new() })));
    }
    {
        let mut guard = nv_bridge::bridge();
        let st = guard.as_mut().ok_or("gate lost the bridge")?;
        for tex in [second, third] {
            let Some((_, Op::Frame(mut rec))) = sess.queue.pop_front() else { return Err("lost an embedded frame".into()) };
            let last = sess.last_fence;
            crate::ensure(rec.lent == Some(tex) && matches!(sess.submit_frame(st, &mut rec), Sent::Submitted)
                && sess.last_fence > last, || "embedded draw stalled behind a different slot".into())?;
        }
    }
    // The newest submitted slot is blue. A read of the completed red slot
    // waits for its own writer's fence and never reads the desktop swap.
    world.frame_done(child, win, target::WINDOW, 2, 0, 0, [0.; 2]);
    let read = |owner| {
        let source = sess.window_source(world.session(child).unwrap(), win).ok_or("no embedded front")?;
        checked_op("read child front", HalOp::ReadFront { owner, source })
    };
    crate::ensure(read(reader).is_err(), || "a reader captured another owner's private slot".into())?;
    let captured = read(owner)?;
    crate::ensure(matches!(captured, HalOut::Front(Some((32, 16, rgba))) if rgba.len() == 32 * 16 * 4
        && rgba.chunks_exact(4).all(|p| p == [255, 0, 0, 255])), || "wrong child slot or channel order".into())?;
    crate::ensure(!lock(&sess.tex[&second].source.state).used.capturing(), || "completed copy still pins the slot".into())?;
    checked_op("finish sampling", HalOp::Unshare { owner: reader, handle })?;
    for handle in handles { checked_op("release child slot", HalOp::Free { owner, handle: handle.into() })?; }
    println!("[PASS] embedded_child_submissions slots=3 busy=0");
    Ok(())
}

fn hal_step_never_waits_for_any_op(a: u64, b: u64) -> Result<(), String> {
    for owner in [a, b] {
        let opened = checked_op("Open", HalOp::Open { owner })?;
        crate::ensure(matches!(opened, HalOut::Opened(_)), || "Open returned no channel".into())?;
    }
    let HalOut::Alloc(handle, ptr) = checked_op("Alloc", HalOp::Alloc { owner: a, bytes: 32, kind: AllocKind::SampledTexture })? else {
        return Err("Alloc returned no address".into());
    };
    checked_op("Write", HalOp::Write { owner: a, handle: handle.into(), at: 4, bytes: vec![1, 3, 5, 7], kind: WriteKind::Ordered })?;
    let invalid = HalOp::Write { owner: a, handle: (1u64 << 32) | u64::from(handle), at: 0, bytes: Vec::new(), kind: WriteKind::Ordered };
    crate::ensure(checked_op("out-of-range handle", invalid).is_err(), || "a wide handle aliased another allocation".into())?;
    let shared = checked_op("Share", HalOp::Share { owner: b, from: a, handle: handle.into() })?;
    crate::ensure(matches!(shared, HalOut::Shared(x) if x == ptr), || "Share mapped a different allocation".into())?;
    checked_op("Free", HalOp::Free { owner: a, handle: handle.into() })?;
    let used = |owner| nv_bridge::bridge().as_ref().and_then(|st| st.hal_budget(owner)).map(|(_, used)| used);
    crate::ensure(used(a).is_some_and(|bytes| bytes > 0), || "Free released pages that another owner still maps".into())?;
    checked_op("Unshare", HalOp::Unshare { owner: b, handle: handle.into() })?;
    crate::ensure(used(a) == Some(0), || "the final Unshare retained the retired source pages".into())?;
    let bytes = STAGING_BYTES + 64;
    let HalOut::Alloc(h, _) = checked_op("large buffer", HalOp::Alloc { owner: a, bytes: bytes as u64, kind: AllocKind::Buffer })? else {
        return Err("missing large buffer".into());
    };
    checked_op("wrapping Write", HalOp::Write { owner: a, handle: h.into(), at: 0, bytes: vec![0x5a; bytes], kind: WriteKind::Ordered })?;
    nv_bridge::s6c_deferred_free(a, h)?;
    crate::ensure(used(a) == Some(0), || "retirement did not refund quota".into())?;
    println!("[PASS] wrapped_worker_upload_and_deferred_free");
    let code = checked_op("Code", HalOp::Code { owner: b, vertex: vec![0; 16], fragment: vec![0; 16] })?;
    crate::ensure(matches!(code, HalOut::Code([v, f]) if v != f), || "Code returned no separate stage images".into())?;
    let HalOut::Swap(swap) = checked_op("Swap", HalOp::Swap { owner: b, w: 1, h: 1 })? else { return Err("Swap returned no chain".into()) };
    {
        let mut guard = nv_bridge::bridge();
        let st = guard.as_mut().ok_or("gate lost the bridge")?;
        let completed = st.hal_poll(b).ok_or("gate lost the rendering channel")?.0;
        crate::ensure(st.swap_commit(b, swap, completed) == Ok(true), || "could not present the cleared swap buffer".into())?;
    }
    let front = checked_op("ReadFront", HalOp::ReadFront { owner: b, source: ReadSource::Swap(swap.into()) })?;
    crate::ensure(matches!(front, HalOut::Front(Some((1, 1, rgba))) if rgba == [0; 4]), || "ReadFront did not return the cleared 1x1 front".into())?;
    checked_op("SwapFree", HalOp::SwapFree { owner: b, swap: swap.into() })?;
    Ok(())
}

/// Encode the same mixed frame twice under quota pressure. Its first draw
/// references the refused mapping, its second draw has its own geometry. The
/// first-vertex methods identify which draw actually made it into the stream.
fn failed_borrow_skips_only_its_draw(st: &mut GpuBridgeState, owner: u64, source: Store, bin: NvDrawBinary) -> Result<(), String> {
    let id = Id::new(0, 1);
    let key = (HOST, id);
    let (quota, used) = st.hal_budget(owner).ok_or("no borrower quota")?;
    let room = quota - used;
    let atlas = Arc::new(AtlasSource { w: 1, h: 1, format: SurfaceFormat::Rgba8, window: false,
        state: Mutex::new(AtlasState::new(source, 1)) });
    let mut sess = Sess::new((1, 1), owner, 0);
    sess.borrowed.insert(key, Borrow { source: atlas.clone(), store: Store::Failed, tic: Some(1), attempt: Some((1, room)) });
    // Only the method stream is inspected. No placeholder address reaches the GPU.
    let store = Store::Ready { handle: 1, ptr: GpuPtr(4096) };
    sess.pipe.insert(id, Pipe { copies: bin.bank_copies(), attrs: bin.vertex_attrs(), bin, label: 0, blend: 0, refused_linear_float: false, code: [store; 2] });
    sess.buf.insert(id, Buf { size: 4096, store, cpu: None });
    let draw = |first, pending_samples| DrawRec { pending_samples, pipeline: id, vb: id, ib: Id::NONE,
        index: [first, 3], inst: Inst::none(1), ranges: (0, 0), bank: (0, 0), scissor: [f32::NAN; 4], flags: 0 };
    let pass = PassRec { color: [Id::NONE; 4], depth: Id::NONE, load: [pass_load::DONT_CARE; 5], clear: [[0.0; 4]; 4],
        clear_depth: 1.0, viewport: [0.0, 0.0, 1.0, 1.0], draws: (0, 2) };
    let mut rec = FrameRec { target: id, kind: target::WINDOW, frame: 0, window: true, lent: None, passes: vec![pass],
        draws: vec![draw(0, (0, 1)), draw(3, (1, 1))], pending_samples: vec![Sample::Borrow(0)],
        borrows: vec![FrameBorrow { key, update: 1, tried: false, ready: false }], ranges: Vec::new(), consts: Vec::new() };
    let back = Surface3d::color_blocklinear(GpuPtr(8192), 1, 1, SurfaceFormat::Rgba8).map_err(|e| e.to_string())?;
    for frame in 1..=2 {
        rec.frame = frame;
        crate::ensure(sess.prepare_borrows(st, &mut rec), || "failed borrow held the frame".into())?;
        let mut pb = PushBuf::new();
        sess.encode(&rec, Some(&back), GpuPtr(0), &mut pb);
        let first: Vec<_> = makepad_os_nv::pushbuf::decode_methods(&pb.words)?.into_iter()
            .filter(|&(_, m, _)| m == makepad_os_nv::eng3d::NVCE97_DRAW_VERTEX_ARRAY_BEGIN_END_A).map(|(_, _, v)| v).collect();
        crate::ensure(first == [3] && sess.outbox.is_empty(), || format!("mixed frame {frame} emitted draws {first:?} or retried without a change"))?;
    }
    for (revision, previous_room) in [(1, room - 4096), (0, room)] {
        rec.borrows[0].tried = false;
        let b = sess.borrowed.get_mut(&key).unwrap();
        b.attempt = Some((revision, previous_room));
        b.store = Store::Failed;
        crate::ensure(!sess.prepare_borrows(st, &mut rec) && matches!(sess.outbox.pop_front(), Some(Job::Share { .. })),
            || "a source update or freed quota did not retry the mapping".into())?;
    }
    check_draw_state(sess, rec, back)
}

/// An isolated draw encodes all its bindings. Replay those bindings for
/// comparison with the state at each draw of the compact, single-pass stream.
fn check_draw_state(mut sess: Sess, mut rec: FrameRec, back: Surface3d) -> Result<(), String> {
    use makepad_os_nv::{eng3d::NVCE97_DRAW_INDEX_BUFFER_BEGIN_END_B, pushbuf::decode_methods};
    let id = rec.target;
    let other = Id::new(1, 1);
    let store = Store::Ready { handle: 2, ptr: GpuPtr(16384) };
    sess.buf.insert(other, Buf { size: 1024, store, cpu: None });
    let bin = sess.pipe[&id].bin.clone();
    sess.pipe.insert(other, Pipe { copies: bin.bank_copies(), attrs: bin.vertex_attrs(), bin, label: 0,
        blend: 0, refused_linear_float: false, code: [store; 2] });
    rec.draws = (0..24).map(|i| DrawRec {
        pending_samples: (0, 0), pipeline: if i < 12 { id } else { other },
        vb: if i < 8 { id } else { other }, ib: if i < 16 { id } else { other },
        index: [i * 3, 3], inst: Inst::buffer(id, i, 1), ranges: (0, 0), bank: (i as usize * BANK_ALIGN, BANK_ALIGN),
        scissor: if i < 4 { [f32::NAN; 4] } else { [0., 0., 1., 1.] },
        flags: if i < 20 { 0 } else { Draw::INDEX_U32 },
    }).collect();
    let mut full = PushBuf::new();
    rec.passes[0].draws = (0, 0);
    sess.encode(&rec, Some(&back), GpuPtr(32768), &mut full);
    let prefix = full.words.len();
    let mut one = PushBuf::new();
    for i in 0..rec.draws.len() {
        rec.passes[0].draws = (i, i + 1);
        one.words.clear();
        sess.encode(&rec, Some(&back), GpuPtr(32768), &mut one);
        full.words.extend_from_slice(&one.words[prefix..]);
    }
    rec.passes[0].draws = (0, rec.draws.len());
    let mut compact = PushBuf { words: Vec::with_capacity(full.words.len()) };
    let capacity = compact.words.capacity();
    sess.encode(&rec, Some(&back), GpuPtr(32768), &mut compact);
    crate::ensure(compact.words.capacity() == capacity && compact.words.len() * 2 < full.words.len(),
        || format!("draw state used {} words vs {} fully bound", compact.words.len(), full.words.len()))?;
    let states = |pb: &PushBuf| -> Result<Vec<_>, String> {
        let mut state = BTreeMap::new();
        let mut draws = Vec::new();
        for (sub, method, value) in decode_methods(&pb.words)? {
            state.insert((sub, method), value);
            if method == NVCE97_DRAW_INDEX_BUFFER_BEGIN_END_B { draws.push(state.clone()); }
        }
        Ok(draws)
    };
    let actual = states(&compact)?;
    crate::ensure(actual.len() == rec.draws.len() && actual == states(&full)?, || "indexed draw state changed".into())?;
    println!("[PASS] draw state at {} draws: {} vs {} words", actual.len(), compact.words.len(), full.words.len());
    Ok(())
}

/// A held Share fails locally even if an old task names the source's fence.
fn share_expiry_keeps_host_and_peer(a: u64, b: u64) -> Result<(), String> {
    let from = owner_of(HOST);
    let open = nv_bridge::bridge().as_ref().is_some_and(|st| st.hal_budget(from).is_some());
    if !open { checked_op("opening HOST", HalOp::Open { owner: from })?; }
    let test = (|| {
        let HalOut::Alloc(h, ptr) = checked_op("HOST atlas", HalOp::Alloc { owner: from, bytes: 4, kind: AllocKind::SampledTexture })? else {
            return Err("missing HOST atlas".into());
        };
        let share = |owner| HalOp::Share { owner, from, handle: h.into() };
        checked_op("peer borrow", share(b))?;
        let used = || nv_bridge::bridge().as_ref().and_then(|st| st.hal_budget(from));
        let before = used().ok_or("no HOST quota")?;
        let bin = NvDrawBinary::decode(&crate::s6c_scene("mesh")?.pipelines[0]).map_err(|e| e.to_string())?;
        {
            let mut guard = nv_bridge::bridge();
            failed_borrow_skips_only_its_draw(guard.as_mut().ok_or("no bridge")?, a, Store::Ready { handle: h, ptr }, bin)?;
        }
        let mut expired = HalTask::new(share(a));
        *expired.waiting_mut() = Some(Wait { chan: nv_bridge::WaitChan::Domain(from), fence: u64::MAX, deadline_ms: 0 });
        {
            let mut guard = nv_bridge::bridge();
            let st = guard.as_mut().ok_or("no bridge")?;
            crate::ensure(matches!(st.hal_step(&mut expired), Err(makepad_os_nv::NvError::GspTimeout(_))), || "pending Share did not expire".into())?;
        }
        let invalid = HalOp::Share { owner: a, from, handle: u64::MAX };
        crate::ensure(checked_op("invalid Share", invalid).is_err() && used() == Some(before), || "Share failure changed HOST".into())?;
        crate::ensure(matches!(checked_op("borrow after expiry", share(a))?, HalOut::Shared(p) if p == ptr), || "next HOST borrow failed".into())?;
        checked_op("retire HOST atlas", HalOp::Free { owner: from, handle: h.into() })?;
        checked_op("release new borrower", HalOp::Unshare { owner: a, handle: h.into() })?;
        crate::ensure(used() == Some(before), || "Share failure lost the peer mapping".into())?;
        checked_op("release peer borrow", HalOp::Unshare { owner: b, handle: h.into() })?;
        crate::ensure(used().is_some_and(|(_, bytes)| bytes < before.1), || "last peer retained atlas pages".into())
    })();
    if !open { checked_op("closing gate HOST", HalOp::Close { owner: from })?; }
    test
}

fn owner_jobs_finish_in_arrival_order(answers: &[Completion], tag: Tag) -> Result<(), String> {
    match answers {
        [Completion::Session(Done::Store { tag: first, result: Ok(_), .. }), Completion::Session(Done::Free { tag: second, .. })]
            if *first == tag && *second == tag => Ok(()),
        _ => Err("the ready owner's allocation, header write and free did not finish in arrival order".into()),
    }
}

fn stalled_owner_does_not_delay_another(a: u64, b: u64) -> Result<(), String> {
    let (ta, tb) = ((1, 1), (2, 1));
    let mut scheduler = Scheduler::default();
    let HalOut::Alloc(pool, ptr) = checked_op("allocating the ready owner's header pool", HalOp::Alloc { owner: b, bytes: 32, kind: AllocKind::Buffer })? else {
        return Err("the ready owner has no header pool".into());
    };
    let private_pool = HalOp::Share { owner: a, from: b, handle: pool.into() };
    crate::ensure(checked_op("lending a private buffer", private_pool).is_err(), || "the texture header pool could be lent".into())?;
    scheduler.sessions.insert(tb, WorkerSess { tic: (pool, ptr, 1), tic_bytes: vec![0; 32] });
    let used_with_pool = nv_bridge::bridge().as_ref().and_then(|st| st.hal_budget(b)).ok_or("the ready owner has no budget")?.1;
    scheduler.accept(Job::Store { tag: ta, owner: a, key: Key::Consts(32), bytes: 32, tic: None });
    scheduler.turn(nv_bridge::bridge().as_mut());
    // Hold A's first allocation on a fence that its channel has never issued. No sleep or
    // wall-clock race is needed to keep it pending through B's entire job sequence.
    let set_wait = |scheduler: &mut Scheduler, deadline_ms| -> Result<(), String> {
        let active = scheduler.active.get_mut(&a).ok_or("the held owner has no active task")?;
        let mut slot = active.steps.0.borrow_mut();
        let Slot::Task(task) = &mut *slot else { return Err("the held owner has no bridge operation".into()) };
        *task.waiting_mut() = Some(Wait { chan: nv_bridge::WaitChan::Domain(a), fence: u64::MAX, deadline_ms });
        Ok(())
    };
    set_wait(&mut scheduler, u64::MAX)?;
    scheduler.accept(Job::Store { tag: tb, owner: b, key: Key::Consts(4), bytes: 4,
                                  tic: Some(TicEntry { index: 0, w: 1, h: 1, format: SurfaceFormat::Rgba8 }) });
    scheduler.accept(Job::Free { tag: tb, owner: b, handles: vec![pool], swaps: Vec::new(), tic: None });
    let tx = nv_bridge::transport().ok_or("gate lost the transport")?;
    let mut answers = Vec::new();
    while answers.len() < 2 {
        let (snapshot, remaining) = {
            let mut guard = nv_bridge::bridge();
            let st = guard.as_mut().ok_or("gate lost the bridge")?;
            let snapshot = tx.fence_snapshot(st.fence_irq()).map_err(|e| e.to_string())?;
            answers.extend(scheduler.turn(Some(st)));
            crate::ensure(scheduler.active.contains_key(&a), || "the held owner completed before its deadline".into())?;
            if scheduler.ready() || answers.len() >= 2 { continue }
            let w = scheduler.active.get(&b).and_then(|b| b.waiting).ok_or("the ready owner stopped progressing")?;
            if !matches!(st.wait_reached(&w), Ok(false)) { continue }
            (snapshot, w.deadline_ms.saturating_sub(tx.monotonic_ns() / 1_000_000))
        };
        if remaining > 0 { let _ = tx.wait_fence_event(snapshot, remaining.min(u64::from(u32::MAX)) as u32); }
    }
    owner_jobs_finish_in_arrival_order(&answers, tb)?;
    crate::ensure(nv_bridge::bridge().as_ref().and_then(|st| st.hal_budget(b)).is_some_and(|(_, used)| used == used_with_pool),
        || "the ready owner's Free left its old header pool allocated".into())?;
    set_wait(&mut scheduler, 0)?;
    let mut guard = nv_bridge::bridge();
    let st = guard.as_mut().ok_or("gate lost the bridge")?;
    let answers = scheduler.turn(Some(st));
    crate::ensure(matches!(answers.as_slice(), [Completion::Session(Done::Store { result: Err(_), .. })]), || "the held owner failed to report its expired fence".into())?;
    crate::ensure(st.hal_budget(a).is_none() && st.hal_budget(b).is_some(), || "fence expiry did not retire the held owner in isolation".into())
}

fn check_resolve_blend_matrix() -> Result<(), String> {
    use makepad_os_nv::eng3d::{
        nvce97_set_blend, NVCE97_SET_BLEND_ALPHA_DEST_COEFF, NVCE97_SET_BLEND_ALPHA_OP,
        NVCE97_SET_BLEND_ALPHA_SOURCE_COEFF, NVCE97_SET_BLEND_COLOR_DEST_COEFF,
        NVCE97_SET_BLEND_COLOR_OP, NVCE97_SET_BLEND_COLOR_SOURCE_COEFF,
    };

    crate::ensure(resolve_blend(0, 0).is_none(), || "NONE (Draw::BLEND == 0) must disable blend".into())?;
    crate::ensure(resolve_blend(0, pipeline_blend::ADD).is_none(), || "Draw::BLEND == 0 must override ADD".into())?;
    crate::ensure(resolve_blend(Draw::BLEND, pipeline_blend::RAW).is_none(), || "RAW must disable blend".into())?;
    crate::ensure(resolve_blend(Draw::BLEND, pipeline_blend::RAW | pipeline_blend::ADD).is_none(), || "RAW|ADD must disable blend".into())?;
    crate::ensure(resolve_blend(Draw::BLEND, pipeline_blend::RAW | pipeline_blend::MAX).is_none(), || "RAW|MAX must disable blend".into())?;
    crate::ensure(resolve_blend(Draw::BLEND, 0) == Some(Blend::PREMUL_OVER), || "default Draw::BLEND must map to PREMUL_OVER".into())?;
    crate::ensure(resolve_blend(Draw::BLEND, pipeline_blend::ADD) == Some(Blend::ADD), || "ADD must map to Blend::ADD".into())?;
    crate::ensure(
        resolve_blend(Draw::BLEND, pipeline_blend::MAX)
            == Some(Blend {
                color_op: BlendOp::Max,
                src_color: BlendFactor::One,
                dst_color: BlendFactor::OneMinusSrcAlpha,
                alpha_op: BlendOp::Max,
                src_alpha: BlendFactor::One,
                dst_alpha: BlendFactor::OneMinusSrcAlpha,
            }),
        || "MAX must map to BlendOp::Max".into(),
    )?;
    crate::ensure(resolve_blend(Draw::BLEND, pipeline_blend::MAX | pipeline_blend::ADD) == Some(Blend::MAX), || "MAX|ADD must map to Blend::MAX".into())?;

    // Verify Push3d::set_raster encodes the exact NVCE97 blend register values for NONE, PREMUL, ADD, MAX.
    let check_encoded = |blend: Option<Blend>, expect_enable: u32, expect_op: Option<(u32, u32, u32)>| -> Result<(), String> {
        let mut pb = PushBuf::new();
        let mut p = Push3d::new(&mut pb);
        p.set_raster(&RasterState {
            viewport: [0.0, 0.0, 64.0, 64.0],
            scissor: None,
            cull: Cull::None,
            depth_test: false,
            depth_write: false,
            depth_func: Compare::Always,
            blend,
            color_mask: 0xF,
        });
        let methods = makepad_os_nv::pushbuf::decode_methods(&pb.words)?;
        let find = |m: u32| methods.iter().rev().find(|&&(_, mm, _)| mm == m).map(|&(_, _, v)| v);
        crate::ensure(find(nvce97_set_blend(0)) == Some(expect_enable), || format!("SET_BLEND(0) mismatch for {blend:?}"))?;
        if let Some((op, src, dst)) = expect_op {
            crate::ensure(find(NVCE97_SET_BLEND_COLOR_OP) == Some(op), || format!("COLOR_OP mismatch for {blend:?}"))?;
            crate::ensure(find(NVCE97_SET_BLEND_COLOR_SOURCE_COEFF) == Some(src), || format!("COLOR_SRC mismatch for {blend:?}"))?;
            crate::ensure(find(NVCE97_SET_BLEND_COLOR_DEST_COEFF) == Some(dst), || format!("COLOR_DST mismatch for {blend:?}"))?;
            crate::ensure(find(NVCE97_SET_BLEND_ALPHA_OP) == Some(op), || format!("ALPHA_OP mismatch for {blend:?}"))?;
            crate::ensure(find(NVCE97_SET_BLEND_ALPHA_SOURCE_COEFF) == Some(src), || format!("ALPHA_SRC mismatch for {blend:?}"))?;
            crate::ensure(find(NVCE97_SET_BLEND_ALPHA_DEST_COEFF) == Some(dst), || format!("ALPHA_DST mismatch for {blend:?}"))?;
        }
        Ok(())
    };
    check_encoded(resolve_blend(0, 0), 0, None)?;
    check_encoded(resolve_blend(Draw::BLEND, pipeline_blend::RAW), 0, None)?;
    check_encoded(resolve_blend(Draw::BLEND, 0), 1, Some((BlendOp::Add as u32, BlendFactor::One as u32, BlendFactor::OneMinusSrcAlpha as u32)))?;
    check_encoded(resolve_blend(Draw::BLEND, pipeline_blend::ADD), 1, Some((BlendOp::Add as u32, BlendFactor::One as u32, BlendFactor::One as u32)))?;
    check_encoded(resolve_blend(Draw::BLEND, pipeline_blend::MAX), 1, Some((BlendOp::Max as u32, BlendFactor::One as u32, BlendFactor::OneMinusSrcAlpha as u32)))?;
    Ok(())
}

/// Gate #7 (`hal_nv_resolve_blend_matrix_and_additive_boot_handoff`):
/// verifies the full `resolve_blend` matrix, renders additive `GalaxyBootScreen` frames on
/// `boot_sid` via `Direct3dChannel`, hands off atomically to `app_sid` frame #1 with zero
/// intermediate black/compositor frames, verifies `WAITS_UNDER_LOCK == 0 && WAITS_UNDER_BRIDGE == 0`,
/// and checks zero VRAM/resource leak on teardown.
pub(crate) fn hal_nv_resolve_blend_matrix_and_additive_boot_handoff(
    pal: &'static makepad_os_core::abi::KernelPalTable,
) -> Result<(), String> {
    use makepad_hal::buffers::{CmdWriter, EventStore};
    use makepad_hal::events::HalEvent;
    use makepad_hal::Hal;
    use relax_boot::baremetal::{BootProgressChannel, BootStage, GalaxyBootConfig, GalaxyBootScreen};
    use std::time::{Duration, Instant};

    check_resolve_blend_matrix()?;

    static CALLBACK_CALLS: AtomicU32 = AtomicU32::new(0);
    static CALLBACK_TS: AtomicU64 = AtomicU64::new(0);
    fn on_first_frame(ts: u64) {
        CALLBACK_TS.store(ts, Ordering::Release);
        CALLBACK_CALLS.fetch_add(1, Ordering::AcqRel);
    }

    CALLBACK_CALLS.store(0, Ordering::Release);
    CALLBACK_TS.store(0, Ordering::Release);
    clear_app_first_frame_callback();
    set_boot_splash_session(0);

    makepad_platform::makepad_script::shader_compile::register_global_draw_dialect(
        dialect::SASS,
        NvDrawBinary::compile_dialect,
    );

    let baseline = nv_bridge::s6c_live()?;
    let stats_before = stats();
    crate::ensure(nv_bridge::open_screen()?.is_none(), || "expected GPU screen presenter for boot handoff gate".into())?;

    let result = (|| -> Result<(), String> {
        let hal = Hal::new();
        Direct3dChannel::register(&hal);
        let progress = Arc::new(BootProgressChannel::new());
        progress.set_stage(BootStage::CompileCrates, 12, 40, "Compiling makepad-wm");

        let config = GalaxyBootConfig {
            app_name: "Makepad WM".to_string(),
            backend: backend_id::NVCHANNEL,
            app_key: 0xB007_6A1A,
            width: pal.fb.width,
            height: pal.fb.height,
            dpi: 1.0,
            star_count: 128,
        };
        let mut boot = GalaxyBootScreen::open(&hal, config, progress.clone())?;
        let boot_sid = boot.session_id();
        set_boot_splash_session(boot_sid);
        on_app_first_frame_callback(on_first_frame);

        let deadline = Instant::now() + Duration::from_secs(10);
        while !boot.pipelines_ready() {
            crate::ensure(Instant::now() < deadline, || "GalaxyBootScreen SASS pipelines timed out".into())?;
            boot.pump_events(&hal, 2_000_000);
        }

        // Render additive Galaxy frames on boot_sid until one completes & scans out on VRAM.
        let mut boot_pixels = None;
        for _ in 0..30 {
            crate::ensure(boot.render_frame(&hal), || "GalaxyBootScreen stopped before app opened".into())?;
            let frame_deadline = Instant::now() + Duration::from_secs(5);
            while boot.frames_submitted() > session_info(boot_sid).map_or(0, |i| i.frames_done) {
                crate::ensure(Instant::now() < frame_deadline, || "boot_sid frame timed out".into())?;
                boot.pump_events(&hal, 2_000_000);
            }
            if boot_pixels.is_none() {
                let read_deadline = Instant::now() + Duration::from_secs(5);
                while Instant::now() < read_deadline {
                    if let Some(px) = hal.window_pixels(boot_sid, Some(boot.window_id())) {
                        boot_pixels = Some(px);
                        break;
                    }
                    boot.pump_events(&hal, 1_000_000);
                }
            }
            if boot_pixels.is_some() {
                break;
            }
        }
        let px_boot = boot_pixels.ok_or("could not read back GalaxyBootScreen pixels")?;
        let bright = px_boot.rgba.chunks_exact(4).any(|p| p[0] > 32 || p[1] > 32 || p[2] > 32);
        crate::ensure(bright, || "additive GalaxyBootScreen frame produced all-dark pixels".into())?;
        let boot_hash = nv_bridge::display_gate::check_window_scan(px_boot)?;
        crate::ensure(CALLBACK_CALLS.load(Ordering::Acquire) == 0, || "callback fired before app opened".into())?;

        // Record scan log cursor before app_sid renders frame #1.
        let start_scan = nv_bridge::display_gate::scan_count();

        // A hidden launch during boot must finish and answer the first host
        // grab without taking scanout or firing the real app's handoff.
        {
            let parent = makepad_hal::session::HiddenSession::new(&hal);
            let launch = hal.with_world(|w| w.start_domain(parent.id(), 1, "app".into(), String::new()));
            let child = hal.open(&OpenReq { backend: backend_id::AUTO, parent: parent.id(),
                app_key: launch.app_key, ..Default::default() });
            let sid = child.session;
            crate::ensure(sid == launch.domain && child.flags & (info_flags::EMBEDDED | info_flags::DIRECT_DISPLAY) == info_flags::EMBEDDED,
                || "hidden launch did not open an embedded session".into())?;
            let win = Id::new(0, 1);
            let mut cw = CmdWriter::new(sid);
            cw.window_create(win, window_kind::NORMAL, Id::NONE, [0., 0., 32., 16.], false);
            cw.frame_begin(1, FrameMeta::default());
            cw.pass(Pass { kind: pass_kind::DRAW, color: [Id::NONE; 4], depth: Id::NONE,
                load: [pass_load::CLEAR; 5], clear: [[1., 0., 0., 1.]; 4], samples: 1, dpi: 1., ..Default::default() });
            cw.frame_end(win, target::WINDOW | target::SNAPSHOT);
            hal.submit(&cw.buf());
            let mut events = EventStore::new(sid, 64, 4096);
            let deadline = Instant::now() + Duration::from_secs(5);
            loop {
                let left = deadline.saturating_duration_since(Instant::now());
                crate::ensure(!left.is_zero(), || "hidden frame timed out".into())?;
                let mut buf = events.buf();
                let n = hal.pump(left.as_nanos() as u64, &mut buf);
                if events.reader(n, buf.arena_len).any(|(_, ev)| matches!(ev, HalEvent::FrameDone { frame: 1, .. })) { break }
            }
            let px = hal.window_pixels_timeout(sid, Some(win), Duration::from_secs(5)).ok_or("no hidden window readback")?;
            crate::ensure((px.w, px.h, px.rgba.len()) == (32, 16, 32 * 16 * 4)
                && px.rgba.chunks_exact(4).all(|p| p == [255, 0, 0, 255]), || "wrong hidden frame".into())?;
            crate::ensure(CALLBACK_CALLS.load(Ordering::Acquire) == 0, || "hidden app took scanout".into())?;
        }

        // Open app_sid and render a distinct solid green frame #1 at native display size.
        let app_info = hal.open(&OpenReq {
            backend: backend_id::NVCHANNEL,
            app_key: 0xA990_0001,
            dpi_hint: 1.0,
            ..Default::default()
        });
        let app_sid = app_info.session;
        crate::ensure(app_sid != 0 && app_sid != boot_sid, || "failed to open app_sid".into())?;
        let app_win = Id::new(0, 1);
        let mut cw = CmdWriter::new(app_sid);
        cw.window_create(app_win, window_kind::NORMAL, Id::NONE, [0.0, 0.0, pal.fb.width as f32, pal.fb.height as f32], false);
        cw.frame_begin(1, FrameMeta::default());
        let mut load = [pass_load::DONT_CARE; 5];
        load[0] = pass_load::CLEAR;
        cw.pass(Pass {
            kind: pass_kind::DRAW,
            color: [Id::NONE; 4],
            depth: Id::NONE,
            load,
            clear: [[0.1, 0.85, 0.25, 1.0]; 4],
            samples: 1,
            dpi: 1.0,
            ..Default::default()
        });
        cw.frame_end(app_win, target::WINDOW);
        hal.submit(&cw.buf());

        let mut app_events = EventStore::new(app_sid, 64, 4096);
        let mut app_done = false;
        let handoff_deadline = Instant::now() + Duration::from_secs(10);
        while !app_done || CALLBACK_CALLS.load(Ordering::Acquire) == 0 {
            crate::ensure(Instant::now() < handoff_deadline, || "timed out waiting for app_sid frame #1 handoff".into())?;
            let mut buf = app_events.buf();
            let n = hal.pump(2_000_000, &mut buf);
            for (_, ev) in app_events.reader(n, buf.arena_len) {
                if matches!(ev, HalEvent::FrameDone { frame: 1, .. }) {
                    app_done = true;
                }
            }
            boot.pump_events(&hal, 0);
        }
        crate::ensure(CALLBACK_CALLS.load(Ordering::Acquire) == 1, || "app_first_frame callback did not fire once".into())?;
        crate::ensure(CALLBACK_TS.load(Ordering::Acquire) > 0, || "handoff timestamp was zero".into())?;

        // Close boot_sid immediately after handoff; app_sid must stay scanning cleanly.
        boot.close(&hal);

        let mut app_pixels = None;
        let px_deadline = Instant::now() + Duration::from_secs(5);
        while Instant::now() < px_deadline {
            if let Some(px) = hal.window_pixels(app_sid, Some(app_win)) {
                app_pixels = Some(px);
                break;
            }
            let mut buf = app_events.buf();
            let _ = hal.pump(1_000_000, &mut buf);
        }
        let app_hash = nv_bridge::display_gate::check_window_scan(app_pixels.ok_or("could not read app_sid frame #1")?)?;
        crate::ensure(app_hash != boot_hash, || "app_sid frame hash matched boot_sid".into())?;

        // Every scan since start_scan must be strictly in {boot_hash, app_hash} with monotonic transition.
        let end_scan = nv_bridge::display_gate::scan_count();
        let mut saw_app = false;
        for idx in start_scan..end_scan {
            let (from_vram, hash) = nv_bridge::display_gate::scan_at(idx);
            crate::ensure(from_vram, || format!("scan {idx} reverted to firmware GOP during handoff"))?;
            if hash == app_hash {
                saw_app = true;
            } else if hash == boot_hash {
                crate::ensure(!saw_app, || format!("scan {idx} regressed from app_hash back to boot_hash"))?;
            } else {
                return Err(format!("scan {idx} showed unexpected intermediate/black hash {hash:#x} (boot={boot_hash:#x}, app={app_hash:#x})"));
            }
        }
        crate::ensure(saw_app, || "never observed app_hash on scanout".into())?;

        // Pump app_sid until handoff buffer retirement settles, then tear down cleanly.
        let settle_deadline = Instant::now() + Duration::from_secs(5);
        while Instant::now() < settle_deadline {
            let drained = section(|st| st.window_scanout_interval(owner_of(app_sid)).is_none()).unwrap_or(false);
            if drained { break; }
            let mut buf = app_events.buf();
            let _ = hal.pump(2_000_000, &mut buf);
        }
        hal.close(app_sid);
        hal.before_exit();

        let stats_after = stats();
        crate::ensure(stats_after.waits_under_lock == stats_before.waits_under_lock, || "waits_under_lock increased during boot handoff".into())?;
        crate::ensure(stats_after.waits_under_bridge == stats_before.waits_under_bridge, || "waits_under_bridge increased during boot handoff".into())?;
        Ok(())
    })();

    clear_app_first_frame_callback();
    set_boot_splash_session(0);
    let closed = nv_bridge::close_screen();
    result.and(closed)?;
    let live_after = nv_bridge::s6c_live()?;
    crate::ensure(live_after == baseline, || format!("boot handoff gate leaked resources: baseline={baseline:?}, after={live_after:?}"))?;
    Ok(())
}

pub(crate) fn check_worker() -> Result<(), String> {
    cursor::check_routing()?;
    println!("[PASS] cursor_image_and_motion_routing");
    check_resolve_blend_matrix()?;
    let mut staging = StagingRing::default();
    let half = STAGING_BYTES / 2;
    staging.commit(0, half, 1);
    staging.commit(half, STAGING_BYTES, 2);
    crate::ensure(staging.room(1, 0).is_none() && staging.room(half, 1) == Some(0)
        && staging.limit(0) == half, || "staging wrap crossed an outstanding read".into())?;
    staging.commit(0, half, 3);
    crate::ensure(staging.room(1, 1).is_none() && staging.room(half, 2) == Some(half),
        || "staging failed to retire one chunk at a time".into())?;
    let ring = ConstRing { handle: 1, base: GpuPtr(4096), stride: 256, fences: [7, 8, 6], next: 0 };
    crate::ensure(ring.available(5).is_none() && ring.available(6) == Some((2, GpuPtr(4608)))
        && ring.available(7) == Some((0, GpuPtr(4096))), || "constant bank reused before retirement".into())?;
    let beat = 16_666_667;
    let phase = 1_234_567;
    crate::ensure(next_frame_beat(phase + 3 * beat + 4_500_000, beat, beat, Some(phase)) == phase + 4 * beat
        && next_frame_beat(phase + beat - 1, beat, beat, Some(phase)) == phase + 2 * beat,
        || "frame deadline lost latch phase or repeated a beat".into())?;
    let (a, b) = (0x6e02_0000_0000_0001, 0x6e02_0000_0000_0002);
    let checked = hal_step_never_waits_for_any_op(a, b)
        .and_then(|()| share_expiry_keeps_host_and_peer(a, b))
        .and_then(|()| embedded_child_submissions(b, a))
        .and_then(|()| stalled_owner_does_not_delay_another(a, b))
        .and_then(|()| {
            let HalOut::Alloc(handle, _) = checked_op("header pool", HalOp::Alloc { owner: b, bytes: 32, kind: AllocKind::Buffer })? else {
                return Err("no header pool".into());
            };
            nv_bridge::s6c_expired_header(b, handle)
        });
    let close_a = checked_op("Close A", HalOp::Close { owner: a });
    let close_b = checked_op("Close B", HalOp::Close { owner: b });
    checked.and(close_a.map(|_| ())).and(close_b.map(|_| ()))?;
    println!("[PASS] check_resolve_blend_matrix");
    println!("[PASS] share_expiry_keeps_host_and_peer");
    println!("[PASS] failed_borrow_skips_only_its_draw");
    println!("[PASS] expired_header_write_stops_consumer");
    println!("[PASS] hal_step_never_waits_for_any_op");
    println!("[PASS] stalled_owner_does_not_delay_another");
    println!("[PASS] owner_jobs_finish_in_arrival_order");
    Ok(())
}
}
