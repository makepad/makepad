//! The HAL's channel backend (Slice 6C): `Direct3dChannel` draws every session's frames on a
//! hardware channel of the session's own, in the session's own GPU address space, into swap
//! chains of raw VRAM.
//!
//! HAL hooks record commands and try to submit them without waiting. The worker advances
//! each owner's resource jobs in FIFO order. Window-only frames can supersede an earlier
//! unsent frame. A session above its queue budget waits on its own submitting thread.

use crate::nv_bridge::{self, AllocKind, GpuBridgeState, HalOp, HalOut, HalTask, Step, Wait};
use makepad_hal::buffers::{self, CmdView, PipelineBlob};
use makepad_hal::exec::{self, Gpu, PipeStatus, SubmittedFrame};
use makepad_hal::ledger::Kind;
use makepad_hal::session::{BufferObj, Session, TextureObj, World, HOST};
use makepad_hal::types::*;
use makepad_hal::{Backend, BackendCtx, FastMap, Pixels, SessionNotify};
use makepad_os_nv::eng3d::{Blend, BlendFactor, BlendOp, Compare, Cull, Push3d, RasterState, Stage, StageCode, VertexAttr, VertexStream};
use makepad_os_nv::gfx_bin::{block, checked_runs, texture_rect_bytes, BankCopy, DrawBounds, DrawBoundsCause, NvDrawBinary};
use makepad_os_nv::pushbuf::{split_methods, PushBuf};
use makepad_os_nv::surface::{Surface3d, SurfaceFormat, MAX_SURFACE_DIM};
use makepad_os_nv::tic::{self, Tic, Tsc, TscAddress, TscFilter};
use makepad_os_nv::{GpuPtr, NvTransport, PinnedId};
use std::cell::RefCell;
use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::future::{poll_fn, Future};
use std::pin::Pin;
use std::rc::Rc;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::sync::mpsc::{self, Receiver, Sender, SyncSender, TryRecvError, TrySendError};
use std::sync::{Arc, Mutex, MutexGuard};
use std::thread::JoinHandle;
use std::task::{Context, Poll, Waker};

/// A session's owner id on the bridge: its channel, quota and buffers go by it.
const OWNER_BASE: u64 = 0x6C00_0000_0000_0000;
/// The pinned buffer a session's uploads and constant banks pass through. An upload longer
/// than it goes in pieces.
// A band contains at least one full row, including the widest supported float texture.
pub(crate) const STAGING_BYTES: usize = (16 * MAX_SURFACE_DIM as usize).next_multiple_of(4096);
const STAGE_ALIGN: usize = 64;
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
static INFO: Mutex<BTreeMap<u32, SessionInfo>> = Mutex::new(BTreeMap::new());
static BOOT_SPLASH_SESSION: AtomicU32 = AtomicU32::new(0);
static ON_APP_FIRST_FRAME: Mutex<Option<fn(u64)>> = Mutex::new(None);
static ON_APP_FIRST_FRAME_ARMED: AtomicBool = AtomicBool::new(false);
const DEFAULT_BEAT_NS: u64 = 16_666_667;

/// Register `sid` as the active bare-metal boot splash session (`0` clears boot handoff mode).
pub fn set_boot_splash_session(sid: u32) {
    BOOT_SPLASH_SESSION.store(sid, Ordering::Release);
}

/// Register a callback invoked with the monotonic timestamp (`ns`) when the first application
/// session completes frame #1 and atomically takes direct scanout from the boot splash session.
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

pub fn session_info(sid: u32) -> Option<SessionInfo> {
    lock(&INFO).get(&sid).copied()
}

// The gate takes ownership of the exact words already submitted. Normal sessions do not
// copy or decode their pushbuffers to collect a trace.
static CAPTURE_SESSION: AtomicU64 = AtomicU64::new(u64::MAX);
static WINDOW_RING: Mutex<Option<(usize, Vec<u32>)>> = Mutex::new(None);

pub(crate) fn capture_window_ring(sid: u32) {
    *lock(&WINDOW_RING) = None;
    CAPTURE_SESSION.store(u64::from(sid), Ordering::Release);
}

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

pub(crate) fn watch_frame(sid: u32) {
    WATCH_FENCE.store(0, Ordering::Relaxed);
    READY_TURNS.store(0, Ordering::Relaxed);
    WATCH_ANSWERED.store(0, Ordering::Relaxed);
    WATCH_SESSION.store(u64::from(sid), Ordering::Release);
}

pub(crate) fn ready_frame_turns() -> Option<u64> {
    WATCH_SESSION.store(u64::MAX, Ordering::Release);
    (WATCH_ANSWERED.load(Ordering::Acquire) != 0).then(|| READY_TURNS.load(Ordering::Acquire))
}

pub fn owner_of(sid: u32) -> u64 {
    OWNER_BASE | u64::from(sid)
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

/// A texture: RGBA8 rows at the colour-target pitch (a BGRA8 one has its uploads turned), or
/// a block-linear DEPTH32F target.
struct AtlasState {
    store: Store,
    /// Last update recorded, and the last update handed to the owner's GPU.
    recorded: u64,
    submitted: u64,
    fence: u64,
}

struct AtlasSource {
    state: Mutex<AtlasState>,
    w: u32,
    h: u32,
    float: bool,
}

struct Borrow {
    source: Arc<AtlasSource>,
    store: Store,
    tic: Option<u32>,
    // Source revision and available quota when the last Share was issued.
    attempt: Option<(u64, u64)>,
}

struct Tex {
    w: u32,
    h: u32,
    depth: bool,
    bgra: bool,
    float: bool,
    source: Arc<AtlasSource>,
    retiring: bool,
    store: Store,
    /// Its entry in the session's texture header pool, when it is sampled.
    tic: Option<u32>,
}

impl Tex {
    fn pitch(&self) -> u32 {
        texture_pitch(self.w, self.float)
    }
    fn surface(&self) -> Option<Surface3d> {
        let ptr = self.store.ptr()?;
        if self.float { return None }
        if self.depth { Surface3d::depth(ptr, self.w, self.h, 1).ok() } else { Surface3d::color(ptr, self.w, self.h, SurfaceFormat::Rgba8).ok() }
    }
}

fn texture_pitch(w: u32, float: bool) -> u32 {
    (w * if float { 16 } else { 4 }).next_multiple_of(makepad_os_nv::surface::PITCH_TARGET_ALIGN)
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
    /// Pre-allocated, pre-zeroed direct-scanout fallback scratch (only while `BOOT_SPLASH_SESSION != 0`).
    screen_scratch: Option<Store>,
    /// Chains of earlier sizes, freed when the new one is there.
    old: Vec<u32>,
    /// A snapshot belongs to this swap chain's most recent presented frame.
    presented: u64,
    readback: Option<(u32, u64, Receiver<Option<Pixels>>)>,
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
    Upload { dst: Dst, at: u64, bytes: Vec<u8>, sent: usize },
    UploadRect { dst: Id, x: u32, y: u32, row_bytes: u32, rows: u32, bytes: Vec<u8>, sent_rows: u32, update: u64 },
    Frame(Box<FrameRec>),
    Undrawn { target: Id, kind: u32, frame: u64 },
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
    consts_at: GpuPtr,
    consts_sent: usize,
    words: Option<Vec<u32>>,
    /// The words cut into submissions.
    cuts: Vec<(usize, usize)>,
    next: usize,
    fence: u64,
}

struct InFlight {
    target: Id,
    kind: u32,
    frame: u64,
    fence: u64,
    /// A window's frame that was drawn: it is shown when its fence completes.
    window: bool,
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
    next: u32,
}

impl Pool {
    fn take(&mut self) -> u32 {
        self.free.pop().unwrap_or_else(|| {
            self.next += 1;
            self.next - 1
        })
    }
    fn give(&mut self, index: u32) {
        self.free.push(index);
        self.free.sort_unstable_by(|a, b| b.cmp(a));
    }
}

/// The staging buffer as a ring: bytes go in one after another, and it starts over once the
/// GPU has read all of them.
#[derive(Default)]
struct StagingRing {
    used: usize,
    fence: u64,
}

enum Key {
    Zero,
    Tex(Id),
    Buf(Id),
    /// The buffer of a frame's constant banks, of this many bytes.
    Consts(u64),
    /// Pre-zeroed direct-scanout scratch for window `(id, w, h)` during boot splash handoff.
    ScreenScratch(Id, u32, u32),
}

struct TicEntry {
    float: bool,
    index: u32,
    w: u32,
    h: u32,
}

/// What the worker does, each answered with one `Done` (but `Watch` and `Stop`).
enum Job {
    Open { tag: Tag, owner: u64 },
    Store { tag: Tag, owner: u64, key: Key, bytes: u64, tic: Option<TicEntry> },
    Share { tag: Tag, owner: u64, from: u64, handle: u32, key: (u32, Id), tic: TicEntry },
    Unshare { tag: Tag, owner: u64, handle: u32, tic: Option<u32> },
    Code { tag: Tag, owner: u64, id: Id, images: [Vec<u8>; 2] },
    Swap { tag: Tag, owner: u64, window: Id, w: u32, h: u32 },
    Free { tag: Tag, owner: u64, handles: Vec<u32>, swaps: Vec<u32>, tic: Option<u32> },
    Close { tag: Tag, owner: u64 },
    ReadFront { tag: Tag, owner: u64, swap: u32, reply: Sender<Option<Pixels>> },
    /// A session waits for the GPU: look at who does.
    Watch,
    Interrupt { available: bool },
    Stop,
}

impl Job {
    fn identity(&self) -> Option<(u64, Tag)> {
        match self {
            Self::Open { owner, tag } | Self::Store { owner, tag, .. } | Self::Share { owner, tag, .. }
            | Self::Unshare { owner, tag, .. } | Self::Code { owner, tag, .. } | Self::Swap { owner, tag, .. }
            | Self::Free { owner, tag, .. } | Self::Close { owner, tag } | Self::ReadFront { owner, tag, .. } => Some((*owner, *tag)),
            Self::Watch | Self::Interrupt { .. } | Self::Stop => None,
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
    Store { tag: Tag, key: Key, result: Result<(u32, GpuPtr), i32>, pool: Option<PoolAt> },
    Share { tag: Tag, key: (u32, Id), result: Result<(u32, GpuPtr), i32>, pool: Option<PoolAt> },
    Code { tag: Tag, id: Id, result: Result<[(u32, GpuPtr); 2], i32> },
    Swap { tag: Tag, window: Id, result: Result<u32, i32> },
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

struct Sess {
    budget: Budget,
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
    /// Jobs not yet with the worker, in order; `issued` counts every job ever put here and
    /// `settled` those answered (the worker answers in order).
    outbox: VecDeque<Job>,
    issued: u64,
    settled: u64,
    /// Each with the jobs that must be answered before it can go.
    queue: VecDeque<(u64, Op)>,
    next_op: u64,
    /// Queue sequence of the latest supersedable frame for each live window.
    unsent: FastMap<Id, u64>,
    cur: Option<Flight>,
    in_flight: VecDeque<InFlight>,
    staging: StagingRing,
    tic: Pool,
    /// The buffer of constant banks (handle, address, bytes), the bytes asked for so far, and
    /// a larger one the worker made, taken between frames.
    consts: Option<(u32, GpuPtr, u64)>,
    consts_asked: u64,
    consts_next: Option<(u32, GpuPtr, u64)>,
    completed: u64,
    last_fence: u64,
    fault: Option<u64>,
    frames_done: u64,
    frames_shown: u64,
    flips: u64,
    said_deferred: bool,
    said_display_error: bool,
    next_display_tick: Option<u64>,
    /// Window whose first completed frame is waiting to transfer direct scanout from `BOOT_SPLASH_SESSION`.
    pending_handoff: Option<Id>,
    direct_first_frame_ns: Option<u64>,
    /// The causes of skipped out-of-bounds draws already logged (`DrawBoundsCause` bits).
    said_bounds: u8,
}

impl Sess {
    fn new(tag: Tag, owner: u64, host_soft: u64) -> Sess {
        Sess {
            budget: Budget { host_soft, ..Default::default() },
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
            outbox: VecDeque::new(),
            issued: 0,
            settled: 0,
            queue: VecDeque::new(),
            next_op: 0,
            unsent: FastMap::default(),
            cur: None,
            in_flight: VecDeque::new(),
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
            said_display_error: false,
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

    fn push(&mut self, op: Op) {
        if let Op::Frame(new) = &op {
            if new.window {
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
        self.issue(Job::Free { tag, owner, handles, swaps, tic });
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

    fn answer(&mut self, world: &mut World, f: &InFlight, shown: bool, now: u64) {
        let sid = self.tag.0;
        if f.window && shown {
            if let Some(win) = self.win.get_mut(&f.target) {
                win.presented = win.presented.wrapping_add(1);
            }
            world.window_presented(sid, f.target, f.frame, 0, now);
            self.frames_shown += 1;
            if WATCH_SESSION.load(Ordering::Acquire) == u64::from(sid) && WATCH_FENCE.load(Ordering::Acquire) == f.fence {
                WATCH_ANSWERED.store(1, Ordering::Release);
            }
        }
        world.frame_done(sid, f.target, f.kind, f.frame, 0, now, [0.0; 2]);
        self.frames_done += 1;
    }

    fn answer_completed(&mut self, world: &mut World, now: u64) {
        let stopped = self.fault.is_some() || self.dead.is_some();
        while self.in_flight.front().is_some_and(|f| stopped || f.fence <= self.completed) {
            if let Some(f) = self.in_flight.pop_front() {
                self.answer(world, &f, !stopped, now);
                if !stopped && f.window && self.tag.0 != HOST {
                    let boot_sid = BOOT_SPLASH_SESSION.load(Ordering::Acquire);
                    if boot_sid != 0 && self.tag.0 != boot_sid {
                        self.pending_handoff.get_or_insert(f.target);
                    } else if boot_sid == 0 && ON_APP_FIRST_FRAME_ARMED.swap(false, Ordering::AcqRel) {
                        self.direct_first_frame_ns = Some(now);
                    }
                }
            }
        }
    }

    fn ensure_screen_scratches(&mut self, st: &GpuBridgeState) {
        if BOOT_SPLASH_SESSION.load(Ordering::Acquire) == 0
            || self.tag.0 == HOST
            || self.dead.is_some()
            || self.fault.is_some()
        {
            return;
        }
        let Some((mw, mh, fmt)) = st.screen_mode() else { return };
        if st.screen_window_owner() == Some(self.owner) {
            return;
        }
        let bytes = Surface3d::color_bytes(mw, mh, fmt);
        let mut to_alloc = Vec::new();
        for (&win_id, w) in &mut self.win {
            if (w.w, w.h) == (mw, mh) && w.screen_scratch.is_none() {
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

    fn try_screen_handoff(&mut self, st: &mut GpuBridgeState, now: u64) -> Option<(u32, u64)> {
        let boot_sid = BOOT_SPLASH_SESSION.load(Ordering::Acquire);
        if boot_sid == 0 || self.tag.0 == HOST || self.fault.is_some() || self.dead.is_some() {
            return None;
        }
        let Some((mw, mh, _)) = st.screen_mode() else { return None };
        if self.tag.0 == boot_sid {
            if st.screen_window_owner().is_none() {
                let candidate = self.win.iter().find_map(|(&win_id, w)| {
                    if (w.w, w.h) == (mw, mh) {
                        let swap_h = w.swap.handle()?;
                        let scratch_h = w.screen_scratch.and_then(|s| s.handle())?;
                        Some((win_id, (w.presented > 0).then_some(swap_h), scratch_h))
                    } else {
                        None
                    }
                });
                if let Some((win_id, initial_swap, scratch_h)) = candidate {
                    if st
                        .select_screen_window_with_scratch(
                            self.owner,
                            win_id,
                            initial_swap,
                            scratch_h,
                            DEFAULT_BEAT_NS,
                        )
                        .is_ok()
                    {
                        if let Some(w) = self.win.get_mut(&win_id) {
                            // Ownership of `scratch_handle` transferred to `DirectWindow`.
                            w.screen_scratch = None;
                        }
                    }
                }
            }
            return None;
        }
        let win_id = self.pending_handoff?;
        let Some(w) = self.win.get(&win_id) else {
            self.pending_handoff = None;
            return None;
        };
        if (w.w, w.h) != (mw, mh) {
            self.pending_handoff = None;
            return None;
        }
        let (Some(swap_h), Some(scratch_h)) = (w.swap.handle(), w.screen_scratch.and_then(|s| s.handle())) else {
            return None;
        };
        let boot_owner = owner_of(boot_sid);
        let transferred = match st.screen_window_owner() {
            Some(cur) if cur == boot_owner => st.transfer_screen_window_with_scratch(
                boot_owner,
                self.owner,
                win_id,
                Some(swap_h),
                scratch_h,
                DEFAULT_BEAT_NS,
            ),
            None => st.select_screen_window_with_scratch(
                self.owner,
                win_id,
                Some(swap_h),
                scratch_h,
                DEFAULT_BEAT_NS,
            ),
            Some(_) => return None,
        };
        if transferred.is_ok() {
            if let Some(w) = self.win.get_mut(&win_id) {
                // Ownership of `scratch_handle` transferred to `DirectWindow`.
                w.screen_scratch = None;
            }
            self.pending_handoff = None;
            if BOOT_SPLASH_SESSION
                .compare_exchange(boot_sid, 0, Ordering::AcqRel, Ordering::Acquire)
                .is_ok()
            {
                return Some((boot_sid, now));
            }
        }
        None
    }

    /// One look at the session's GPU and as much of its queue as goes without waiting. Returns
    /// `(want_again, handoff_completed)` where `handoff_completed` is `Some((boot_sid, now))`
    /// when this turn atomically transferred direct scanout from `boot_sid` to this session.
    fn advance(&mut self, st: &mut GpuBridgeState, world: &mut World, now: u64) -> (bool, Option<(u32, u64)>) {
        // Release a latched surface before retrying a queued frame. The display's
        // release semaphore may be the last event until that frame reaches the GPU.
        if let Err(error) = st.advance_window_scanout(self.owner) {
            if !self.said_display_error {
                self.said_display_error = true;
                println!("[hal-nv] session {}: direct window flip: {error}", self.tag.0);
            }
        }
        let was_running = self.dead.is_none() && self.fault.is_none();
        if let Some((done, fault)) = st.hal_poll(self.owner) {
            self.completed = done;
            if self.fault.is_none() && fault.is_some() {
                self.fault = fault;
                println!("[hal-nv] session {}: its channel stopped on a GPU fault; its frames are answered and not shown", self.tag.0);
            }
        } else if self.opened.is_some() {
            self.dead = Some(-ENODEV);
        }
        if was_running && (self.dead.is_some() || self.fault.is_some()) {
            for tex in self.tex.values().chain(&self.retired) {
                lock(&tex.source.state).store = Store::Failed;
            }
        }
        self.ensure_screen_scratches(st);
        self.answer_completed(world, now);
        let mut handoff = self.try_screen_handoff(st, now).or_else(|| self.direct_first_frame_ns.take().map(|ns| (0, ns)));
        let mut busy = None;
        while let Some((needs, op)) = self.queue.pop_front() {
            if needs > self.settled {
                // The worker's answer wakes the session.
                self.queue.push_front((needs, op));
                break;
            }
            let charge = op.host_bytes();
            if self.fault.is_some() || self.dead.is_some() {
                if let Some((_, surface)) = self.cur.take().and_then(|cur| cur.back) { st.swap_cancel(self.owner, surface); }
                match op {
                    Op::Frame(rec) => self.in_flight.push_back(InFlight { target: rec.target, kind: rec.kind, frame: rec.frame, fence: 0, window: false }),
                    // What it held goes with the session.
                    Op::Drop(dst) => self.forget(dst),
                    Op::Undrawn { target, kind, frame } => self.in_flight.push_back(InFlight { target, kind, frame, window: false, fence: 0 }),
                    Op::Unshare(key) => self.unshare(key),
                    Op::Upload { .. } | Op::UploadRect { .. } => {}
                }
                self.budget.release(charge);
                continue;
            }
            match op {
                Op::Upload { dst, at, bytes, mut sent } => {
                    if !self.upload(st, dst, at, &bytes, &mut sent) {
                        self.queue.push_front((needs, Op::Upload { dst, at, bytes, sent }));
                        busy = Some("its channel or its staging buffer has no room for an upload yet");
                        break;
                    }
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
                            } else if x == 0 && y == 0 && rows == t.h && row_bytes == t.w * if t.float { 16 } else { 4 } {
                                state.store = t.store;
                            }
                            state.submitted = update;
                            state.fence = self.last_fence;
                        },
                    }
                }
                Op::Undrawn { target, kind, frame } => {
                    self.in_flight.push_back(InFlight { target, kind, frame, fence: self.last_fence, window: false });
                }
                Op::Unshare(key) => self.unshare(key),
                Op::Frame(mut rec) => match self.submit_frame(st, &mut rec) {
                    Sent::Submitted => {}
                    Sent::Undrawn => {
                        self.cur = None;
                        self.in_flight.push_back(InFlight { target: rec.target, kind: rec.kind, frame: rec.frame, fence: self.last_fence, window: false });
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
        if let Some((done, _)) = st.hal_poll(self.owner) {
            self.completed = done;
        }
        self.answer_completed(world, now);
        if handoff.is_none() {
            handoff = self.try_screen_handoff(st, now).or_else(|| self.direct_first_frame_ns.take().map(|ns| (0, ns)));
        }
        self.flips = st.hal_flips(self.owner);
        if let Some(why) = busy {
            DEFERRED.fetch_add(1, Ordering::Relaxed);
            if !self.said_deferred {
                self.said_deferred = true;
                println!("[hal-nv] session {}: {why}; {} operations stay queued until its GPU has moved (said once)", self.tag.0, self.queue.len());
            }
        }
        // The polling display does not request GSP semaphore interrupts. A Cx blocked
        // inside its GPU pump must still see the display release the previous back buffer.
        self.next_display_tick = st.window_scanout_interval(self.owner).map(|beat| now.saturating_add(beat));
        let want = self.next_display_tick.is_some()
            || self.pending_handoff.is_some()
            || busy.is_some()
            || !self.in_flight.is_empty()
            || !self.retired.is_empty();
        (want, handoff)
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
        let at = self.staging.used.next_multiple_of(STAGE_ALIGN);
        if at + n <= STAGING_BYTES {
            return Some(at);
        }
        if let Some((done, _)) = st.hal_poll(self.owner) {
            self.completed = done;
        }
        (self.staging.fence <= self.completed).then_some(0)
    }

    /// Copies `bytes[*sent..]` to `dst` through the staging buffer, on the session's own
    /// channel. `Ok(false)`: no room yet, `sent` says how far it got.
    fn stage_to(&mut self, st: &mut GpuBridgeState, dst: GpuPtr, bytes: &[u8], sent: &mut usize) -> Result<bool, i32> {
        let staging = self.opened.map(|o| o.staging).ok_or(-ENODEV)?;
        while *sent < bytes.len() {
            let n = (bytes.len() - *sent).min(STAGING_BYTES);
            let Some(at) = self.room(st, n) else { return Ok(false) };
            st.hal_stage(staging, at, &bytes[*sent..*sent + n])?;
            let Some(fence) = st.hal_upload(self.owner, staging, at as u64, GpuPtr(dst.0 + *sent as u64), n as u64)? else { return Ok(false) };
            self.staging = StagingRing { used: at + n, fence };
            self.last_fence = self.last_fence.max(fence);
            *sent += n;
        }
        Ok(true)
    }

    /// False: no room yet. An upload to an object without storage, or one the device refuses,
    /// is dropped (and said).
    fn upload(&mut self, st: &mut GpuBridgeState, dst: Dst, at: u64, bytes: &[u8], sent: &mut usize) -> bool {
        let ptr = match dst {
            Dst::Tex(id) => self.tex.get(&id).and_then(|t| t.store.ptr()),
            Dst::Buf(id) => self.buf.get(&id).and_then(|b| b.store.ptr()),
            Dst::Pipe(_) | Dst::Win(_) => None,
        };
        let Some(ptr) = ptr else { return true };
        match self.stage_to(st, GpuPtr(ptr.0 + at), bytes, sent) {
            Ok(done) => {
                if done { self.buffer_uploads += 1; }
                done
            }
            Err(errno) => {
                println!("[hal-nv] session {}: an upload of {} bytes was refused ({errno})", self.tag.0, bytes.len());
                true
            }
        }
    }

    fn upload_rect(&mut self, st: &mut GpuBridgeState, id: Id, x: u32, y: u32, row: u32, rows: u32, bytes: &[u8], sent: &mut u32) -> Result<bool, i32> {
        let Some(t) = self.tex.get(&id) else { return Err(-ENODEV) };
        let ptr = t.store.ptr().ok_or(-ENODEV)?;
        let pitch = t.pitch();
        let base = ptr.0 + u64::from(y) * u64::from(pitch) + u64::from(x) * if t.float { 16 } else { 4 };
        let staging = self.opened.ok_or(-ENODEV)?.staging;
        let per_band = STAGING_BYTES / row as usize;
        while *sent < rows {
            let count = (rows - *sent).min(per_band as u32);
            let start = *sent as usize * row as usize;
            let size = count as usize * row as usize;
            let Some(at) = self.room(st, size) else { return Ok(false) };
            st.hal_stage(staging, at, &bytes[start..start + size])?;
            let dst = GpuPtr(base + u64::from(*sent) * u64::from(pitch));
            let Some(fence) = st.hal_upload_rect(self.owner, staging, at, dst, pitch, row, count)? else { return Ok(false) };
            self.staging = StagingRing { used: at + size, fence };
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
            if state.submitted < sample.update || state.fence > done {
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
            let tic = TicEntry { index, w: b.source.w, h: b.source.h, float: b.source.float };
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

    fn submit_frame(&mut self, st: &mut GpuBridgeState, rec: &mut FrameRec) -> Sent {
        if self.cur.is_none() {
            if !self.prepare_borrows(st, rec) {
                return Sent::Busy("its atlas upload or read-only mapping is pending");
            }
            if let Some(next) = self.consts_next.take() {
                if let Some((old, _, _)) = self.consts.replace(next) {
                    self.free(vec![old], Vec::new(), None);
                }
            }
            let consts_at = match self.consts {
                _ if rec.consts.is_empty() => GpuPtr(0),
                Some((_, ptr, cap)) if rec.consts.len() as u64 <= cap => ptr,
                _ => return Sent::Undrawn,
            };
            let mut back = None;
            if rec.window {
                match self.win.get(&rec.target).map(|w| w.swap) {
                    Some(Store::Ready { handle, .. }) => match st.acquire_window_target(self.owner, rec.target, handle) {
                        Ok(Some(surface)) => back = Some((handle, surface)),
                        Ok(None) => return Sent::Busy("its window's last frame still renders, or its reader still has the other buffer"),
                        Err(_) => return Sent::Undrawn,
                    },
                    Some(Store::Queued) => return Sent::Busy("its window's swap chain is being made"),
                    Some(Store::Failed) | None => return Sent::Undrawn,
                }
            }
            self.cur = Some(Flight { back, consts_at, consts_sent: 0, words: None, cuts: Vec::new(), next: 0, fence: 0 });
        }
        let Some(mut cur) = self.cur.take() else { return Sent::Undrawn };
        let result = if cur.back.is_some_and(|(swap, s)| !st.window_target_active(self.owner, swap, s)) {
            Sent::Undrawn
        } else {
            self.submit_frame_methods(st, rec, &mut cur)
        };
        if matches!(result, Sent::Busy(_)) {
            self.cur = Some(cur);
        } else if let Some((_, surface)) = cur.back {
            // Commit consumes a scratch acquire. All other exits cancel it, including
            // empty draws and failed encodes after a partial submission.
            st.swap_cancel(self.owner, surface);
        }
        result
    }

    fn submit_frame_methods(&mut self, st: &mut GpuBridgeState, rec: &FrameRec, cur: &mut Flight) -> Sent {
        match self.stage_to(st, cur.consts_at, &rec.consts, &mut cur.consts_sent) {
            Ok(true) => {}
            Ok(false) => {
                return Sent::Busy("its channel or its staging buffer has no room for a frame's constants yet");
            }
            Err(_) => return Sent::Undrawn,
        }
        if cur.words.is_none() {
            let words = self.encode(rec, cur.back.as_ref().map(|b| &b.1), cur.consts_at);
            let Ok(max) = st.hal_submit_words(self.owner) else { return Sent::Undrawn };
            let Ok(runs) = split_methods(&words, max) else { return Sent::Undrawn };
            let mut at = 0;
            for run in runs {
                cur.cuts.push((at, at + run.len()));
                at += run.len();
            }
            cur.words = Some(words);
        }
        while let (Some(&(a, b)), Some(words)) = (cur.cuts.get(cur.next), cur.words.as_ref()) {
            match st.hal_submit(self.owner, &PushBuf { words: words[a..b].to_vec() }) {
                Ok(Some(fence)) => {
                    cur.fence = fence;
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
        self.last_fence = self.last_fence.max(fence);
        let mut window = false;
        if let (Some((handle, surface)), true) = (cur.back, drawn) {
            window = match st.commit_window_target(self.owner, rec.target, handle, surface, fence) {
                Ok(committed) => committed,
                Err(err) => {
                    println!("[hal-nv] session {}: direct window flip: {err}", self.tag.0);
                    false
                }
            };
            if window {
                if WATCH_SESSION.load(Ordering::Acquire) == u64::from(self.tag.0) {
                    let _ = WATCH_FENCE.compare_exchange(0, fence, Ordering::Release, Ordering::Relaxed);
                }
                if CAPTURE_SESSION.load(Ordering::Acquire) == u64::from(self.tag.0) {
                    if let Some(words) = cur.words.take() {
                        lock(&WINDOW_RING).replace((cur.next, words));
                    }
                }
            }
        }
        self.in_flight.push_back(InFlight { target: rec.target, kind: rec.kind, frame: rec.frame, fence, window });
        Sent::Submitted
    }

    /// The frame's 3D methods. A pass whose targets are not there and a draw whose program or
    /// buffers are not are left out.
    fn encode(&self, rec: &FrameRec, back: Option<&Surface3d>, consts_at: GpuPtr) -> Vec<u32> {
        let mut pb = PushBuf::new();
        let mut p = Push3d::new(&mut pb);
        let mut begun = false;
        for pass in &rec.passes {
            let mut colors: Vec<Surface3d> = Vec::new();
            if pass.color.iter().all(Id::is_none) {
                colors.extend(back.copied());
            } else {
                for id in pass.color.iter().take_while(|id| !id.is_none()) {
                    match self.tex.get(id).filter(|t| !t.depth).and_then(Tex::surface) {
                        Some(s) => colors.push(s),
                        None => {
                            colors.clear();
                            break;
                        }
                    }
                }
            }
            let Some(first) = colors.first().copied() else { continue };
            let depth = match pass.depth.is_none() {
                true => None,
                false => match self.tex.get(&pass.depth).filter(|t| t.depth).and_then(Tex::surface) {
                    Some(d) => Some(d),
                    None => continue,
                },
            };
            if !begun {
                begun = true;
                p.init_state();
                if let Some(open) = self.opened {
                    p.set_pools(open.tic, open.tic_entries, open.tsc, SAMPLERS);
                }
            }
            let refs: Vec<&Surface3d> = colors.iter().collect();
            p.set_targets(&refs, depth.as_ref());
            let (tw, th) = (first.w as f32, first.h as f32);
            let mut vp = pass.viewport;
            if !(vp.iter().all(|v| v.is_finite()) && vp[2] > 0.0 && vp[3] > 0.0) {
                vp = [0.0, 0.0, tw, th];
            }
            let base = RasterState { viewport: vp, scissor: None, cull: Cull::None, depth_test: false, depth_write: false, depth_func: Compare::Always, blend: None, color_mask: 0xF };
            p.set_raster(&base);
            let mut clear_depth = (depth.is_some() && pass.load[4] == pass_load::CLEAR).then_some(pass.clear_depth);
            for k in 0..colors.len() {
                if pass.load[k] == pass_load::CLEAR {
                    p.clear(Some((k as u8, pass.clear[k])), clear_depth.take());
                }
            }
            if clear_depth.is_some() {
                p.clear(None, clear_depth);
            }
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
                let mut streams = vec![VertexStream { ptr: vb, len: vb_len, stride: pipe.bin.geometry_stride(), per_instance: false }];
                if pipe.bin.instance_words != 0 {
                    let Some((ptr, len)) = self.buf.get(&d.inst.id).and_then(|b| Some((b.store.ptr()?, b.size))) else { continue };
                    streams.push(VertexStream { ptr, len, stride: pipe.bin.instance_stride(), per_instance: true });
                }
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
                p.set_raster(&RasterState {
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
                });
                p.set_streams(&streams, &pipe.attrs);
                if d.bank.1 != 0 {
                    let at = GpuPtr(consts_at.0 + d.bank.0 as u64);
                    p.set_cbuf0(Stage::Vertex, at, d.bank.1 as u32);
                    p.set_cbuf0(Stage::Fragment, at, d.bank.1 as u32);
                }
                p.set_programs(&StageCode { addr: vs, reg_count: u32::from(pipe.bin.vertex.reg_count) }, &StageCode { addr: fs, reg_count: u32::from(pipe.bin.fragment.reg_count) });
                if let Some((ib, len)) = index {
                    p.set_index_buffer(ib, len, wide);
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
        pb.words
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

    async fn write(&self, owner: u64, handle: u32, at: usize, bytes: Vec<u8>) -> Result<(), i32> {
        self.run(HalOp::Write { owner, handle: handle.into(), at: at as u64, bytes }).await.map(|_| ())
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
fn irq_waiter(arms: Receiver<(u32, u32)>, jobs: SyncSender<Job>, tx: &'static nv_bridge::PalNvTransport, irq: u32) {
    for (seq, timeout_ms) in arms {
        WORKER_WAITS.fetch_add(1, Ordering::Relaxed);
        let available = matches!(tx.wait_irq(irq, seq, timeout_ms), Ok(_) | Err(makepad_os_nv::NvError::GspTimeout(_))
            | Err(makepad_os_nv::NvError::Pci(-4))); // EINTR: an interrupted sleep can be rearmed.
        if jobs.send(Job::Interrupt { available }).is_err() || !available {
            break;
        }
    }
}

fn worker_main(jobs: Receiver<Job>, done: Sender<Done>, shared: Arc<Shared>, notify: SessionNotify,
               tx: &'static nv_bridge::PalNvTransport, irq: u32, timeout_ms: u32, arm: Sender<(u32, u32)>) {
    let mut scheduler = Scheduler::default();
    let mut stopping = false;
    let mut armed = false;
    let mut irq_available = true;
    let mut incoming = None;
    loop {
        // Read the sequence before checking readiness, so an IRQ between the check and sleep
        // is already visible to wait_irq.
        let seq = tx.irq_seq(irq).unwrap_or(0);
        // Cap draining at one mailbox's capacity so producers cannot starve the device turn.
        for job in incoming.take().into_iter().chain(jobs.try_iter().take(JOB_QUEUE)) {
            match job {
                Job::Stop => stopping = true,
                Job::Interrupt { available } => {
                    armed = false;
                    irq_available = available;
                }
                job => scheduler.accept(job),
            }
        }
        let answers = {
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
            scheduler.turn(bridge.as_mut())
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
            notify(sid, true);
        }
        let wants: Vec<u32> = lock(&shared.wants).iter().copied().collect();
        for &sid in &wants {
            notify(sid, true);
        }
        if scheduler.ready() {
            continue;
        }
        if stopping && scheduler.active.is_empty() {
            break;
        }
        let now_ms = tx.monotonic_ns() / 1_000_000;
        let mut remaining = scheduler.deadline().map(|deadline| deadline.saturating_sub(now_ms));
        if !irq_available && !wants.is_empty() {
            let timeout = u64::from(timeout_ms.max(1));
            remaining = Some(remaining.map_or(timeout, |left| left.min(timeout)));
        }
        if remaining == Some(0) { continue }
        if irq_available && !armed && (!wants.is_empty() || remaining.is_some()) {
            // A stopped render channel may only raise a GSP fault interrupt. At the device's
            // normal timeout inspect it even when it did not raise its fence interrupt.
            let delay = remaining.unwrap_or(u64::from(timeout_ms)).clamp(1, u64::from(u32::MAX)) as u32;
            if arm.send((seq, delay.min(timeout_ms.max(1)))).is_err() { break }
            armed = true;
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
    steps.write(owner, tsc_handle, 0, sampler_pool()).await?;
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
            let kind = if matches!(key, Key::Tex(_)) && tic.is_some() { AllocKind::SampledTexture } else { AllocKind::Buffer };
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
            Done::Store { tag, key, result, pool }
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
            Done::Swap { tag, window, result }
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
        Job::ReadFront { tag, owner, swap, reply } => {
            let pixels = match steps.run(HalOp::ReadFront { owner, swap: swap.into() }).await {
                Ok(HalOut::Front(Some((w, h, rgba)))) => Some(Pixels { w, h, rgba }),
                _ => None,
            };
            return (Completion::Pixels(tag.0, reply, pixels), session);
        }
        Job::Watch | Job::Interrupt { .. } | Job::Stop => unreachable!(),
    };
    (Completion::Session(answer), session)
}

// Publish the CPU mirror and new pool handle only after the write succeeds.
async fn place_tic(steps: &Steps, owner: u64, session: Option<&mut WorkerSess>, ptr: GpuPtr, entry: TicEntry) -> Result<Option<PoolAt>, i32> {
    let ws = session.ok_or(-ENODEV)?;
    let pitch = texture_pitch(entry.w, entry.float);
    let words = if entry.float {
        makepad_os_nv::eng3d::tic_rgba32f(ptr, pitch, entry.w, entry.h)
    } else {
        Tic::rgba8(ptr, pitch, entry.w, entry.h).encode()
    }.map_err(nv_bridge::nv_errno)?;
    let header = tic::entry_bytes(&words);
    let at = 32 * entry.index as usize;
    if entry.index < ws.tic.2 {
        steps.write(owner, ws.tic.0, at, header.to_vec()).await?;
        ws.tic_bytes[at..at + 32].copy_from_slice(&header);
        return Ok(None);
    }
    let entries = (entry.index + 1).next_power_of_two();
    let (handle, ptr) = steps.alloc(owner, 32 * u64::from(entries), AllocKind::Buffer).await?;
    let mut bytes = ws.tic_bytes.clone();
    bytes.resize(32 * entries as usize, 0);
    bytes[at..at + 32].copy_from_slice(&header);
    if let Err(errno) = steps.write(owner, handle, 0, bytes).await {
        let _ = steps.run(HalOp::Free { owner, handle: handle.into() }).await;
        return Err(errno);
    }
    let old = ws.tic.0;
    ws.tic = (handle, ptr, entries);
    ws.tic_bytes.resize(32 * entries as usize, 0);
    ws.tic_bytes[at..at + 32].copy_from_slice(&header);
    Ok(Some(PoolAt { ptr, entries, old: Some(old) }))
}

pub struct Direct3dChannel {
    host_soft: u64,
    initial_quota: [u64; 2],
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
}

impl Direct3dChannel {
    /// The backend over the booted bridge, with its worker started. `Hal::register_backend`
    /// takes it under `backend_id::NVCHANNEL`.
    pub fn register(hal: &Arc<makepad_hal::Hal>) {
        let instance = Arc::downgrade(hal);
        hal.register_backend(backend_id::NVCHANNEL, Box::new(move |ctx| Self::new(ctx, Some(instance.clone()))));
    }

    pub fn register_global() {
        makepad_hal::Hal::global().register_backend(backend_id::NVCHANNEL, Box::new(|ctx| Self::new(ctx, None)));
    }

    fn new(ctx: &BackendCtx, private_hal: Option<std::sync::Weak<makepad_hal::Hal>>) -> Result<Box<dyn Backend>, String> {
        use makepad_os_core::abi::{SFI_ARENA_STRIDE, VA_DOM_STATIC_BASE, VA_SFI_BASE};
        // Every isolated client occupies one arena in this range.
        let domains = (VA_DOM_STATIC_BASE - VA_SFI_BASE) / SFI_ARENA_STRIDE;
        let progress = Arc::new(AtomicU64::new(0));
        let (irq, timeout_ms, host_soft, initial_quota) = section(|st| (st.fence_irq(), st.fence_timeout_ms(), st.free_host_bytes() / domains, [st.hal_quota(false), st.hal_quota(true)])).ok_or("the GPU bridge is not up, or taken")?;
        let transport = nv_bridge::transport().ok_or("the GPU transport is not up")?;
        let (jobs, rx) = mpsc::sync_channel(JOB_QUEUE);
        let (tx, done) = mpsc::channel();
        let shared = Arc::new(Shared { wants: Mutex::new(BTreeSet::new()) });
        let theirs = shared.clone();
        let wake = ctx.sessions.clone();
        let generation = progress.clone();
        let notify: SessionNotify = Arc::new(move |sid, window| {
            generation.fetch_add(1, Ordering::Release);
            wake(sid, window);
        });
        let (arm, arms) = mpsc::channel();
        let irq_jobs = jobs.clone();
        let interrupt = std::thread::Builder::new().name("hal-nv-irq".into())
            .spawn(move || irq_waiter(arms, irq_jobs, transport, irq)).map_err(|err| format!("the fence interrupt waiter did not start: {err}"))?;
        let thread = match std::thread::Builder::new().name("hal-nv-worker".into())
            .spawn(move || worker_main(rx, tx, theirs, notify, transport, irq, timeout_ms, arm)) {
            Ok(thread) => thread,
            Err(err) => {
                let _ = interrupt.join();
                return Err(format!("the channel backend's worker did not start: {err}"));
            }
        };
        let ctx = BackendCtx { flags: ctx.flags, wake: ctx.wake.clone(), notify: ctx.notify.clone(), sessions: ctx.sessions.clone() };
        Ok(Box::new(Direct3dChannel { ctx, private_hal, host_soft, initial_quota, budget_session: HOST, progress, sess: BTreeMap::new(), worker: Worker { jobs, done, shared, thread: Some(thread), interrupt: Some(interrupt) }, epoch: 0, closing: VecDeque::new() }))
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
            sess.issue(Job::Store { tag, owner, key: Key::Zero, bytes: 4, tic: Some(TicEntry { index, w: 1, h: 1, float: false }) });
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
                    println!("[hal-nv] session {}: no channel for it ({errno}); its frames are answered and not drawn", tag.0);
                }
                Done::Store { key, result, pool, .. } => {
                    sess.replace_pool(pool);
                    if let Err(errno) = result {
                        println!("[hal-nv] session {}: no VRAM for one of its objects ({errno}); what draws with it is skipped", tag.0);
                    }
                    match key {
                        Key::Zero => sess.zero = Store::of(result),
                        Key::Tex(id) => {
                            if let Some(t) = sess.tex.get_mut(&id) {
                                t.store = Store::of(result);
                                lock(&t.source.state).store = t.store;
                            }
                        }
                        Key::Buf(id) => {
                            if let Some(b) = sess.buf.get_mut(&id) {
                                b.store = Store::of(result);
                            }
                        }
                        Key::Consts(cap) => match result {
                            Ok((handle, ptr)) => {
                                if let Some((skipped, _, _)) = sess.consts_next.replace((handle, ptr, cap)) {
                                    sess.free(vec![skipped], Vec::new(), None);
                                }
                            }
                            Err(_) => sess.consts_asked = sess.consts_next.or(sess.consts).map_or(0, |c| c.2),
                        },
                        Key::ScreenScratch(id, sw, sh) => {
                            if let Some(w) = sess.win.get_mut(&id).filter(|w| {
                                (w.w, w.h) == (sw, sh) && matches!(w.screen_scratch, Some(Store::Queued))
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
                Done::Swap { window, result, .. } => {
                    if let Err(errno) = result {
                        println!("[hal-nv] session {}: no swap chain for a window ({errno}); its frames are answered and not drawn", tag.0);
                    }
                    // A chain for a size the window has left again, or for a window that is
                    // gone, is freed like the ones before it.
                    let old = match sess.win.get_mut(&window) {
                        Some(w) => {
                            w.old.extend(w.swap.handle());
                            w.swap = Store::of(result.map(|handle| (handle, GpuPtr(0))));
                            std::mem::take(&mut w.old)
                        }
                        None => result.ok().into_iter().collect(),
                    };
                    if !old.is_empty() {
                        sess.free(Vec::new(), old, None);
                    }
                }
                Done::Free { tic, .. } => {
                    if let Some(index) = tic {
                        sess.tic.give(index);
                    }
                }
                Done::Closed { .. } => {}
            }
            if tag.0 != stepping {
                (self.ctx.sessions)(tag.0, false);
            }
        }
    }

    /// Hands the session's queue to its GPU as far as that goes without waiting.
    fn flush(&mut self, world: &mut World, sid: u32) {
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
        let advanced = section(|st| sess.advance(st, world, now));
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
        want |= sess.send_jobs(&self.worker);
        sess.publish();
        self.worker.want(sid, want, advanced.is_none());
        // Wake boot_sid and invoke the first-frame callback outside GPU_BRIDGE.
        if let Some((boot_sid, handoff_ns)) = handoff {
            if boot_sid != 0 {
                (self.ctx.sessions)(boot_sid, true);
            }
            ON_APP_FIRST_FRAME_ARMED.store(false, Ordering::Release);
            let cb = lock(&ON_APP_FIRST_FRAME).take();
            if let Some(cb) = cb {
                cb(handoff_ns);
            }
        }
    }
}

impl Backend for Direct3dChannel {
    fn info(&self) -> HalInfo {
        HalInfo {
            session: 0,
            backend: backend_id::NVCHANNEL,
            dialect: dialect::SASS,
            flags: 0,
            formats: 1 << format::RGBA8 | 1 << format::BGRA8 | 1 << format::DEPTH32F | 1 << format::RGBA32F,
            msaa: 1,
            dpi: 1.0,
            max_texture: MAX_SURFACE_DIM,
            max_window: [MAX_SURFACE_DIM, MAX_SURFACE_DIM],
            uniform_align: UNIFORM_ALIGN,
            max_uniform_block: 65_536,
            ..Default::default()
        }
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
        exec::submit(self, world, sid, view);
        if sid != HOST { self.flush(world, HOST); }
        self.flush(world, sid);
    }

    fn step(&mut self, world: &mut World, sid: u32) {
        exec::step_timers(world, sid);
        self.take_answers(sid);
        if sid != HOST { self.flush(world, HOST); }
        self.flush(world, sid);
    }

    fn next_due(&self, world: &World, sid: u32) -> Option<u64> {
        exec::next_timer(world, sid).into_iter().chain(self.sess.get(&sid).and_then(|s| s.next_display_tick)).min()
    }

    /// Start a snapshot or take its completed pixels. The caller holds the HAL lock here:
    /// both asking the worker and taking its reply must leave that thread free immediately.
    fn window_pixels(&mut self, _world: &mut World, sid: u32, window: Option<Id>) -> Option<Pixels> {
        let sess = self.sess.get_mut(&sid)?;
        sess.send_jobs(&self.worker);
        if !sess.outbox.is_empty() { return None }
        let win = match window {
            Some(id) => sess.win.get_mut(&id)?,
            None => sess.win.values_mut().next()?,
        };
        let swap = win.swap.handle()?;
        if let Some((requested_swap, frame, reply)) = &win.readback {
            match reply.try_recv() {
                Err(TryRecvError::Empty) => return None,
                Ok(pixels) if swap == *requested_swap && win.presented == *frame => {
                    win.readback = None;
                    return pixels;
                }
                _ => win.readback = None,
            }
        }
        let (reply, rx) = mpsc::channel();
        if self.worker.jobs.try_send(Job::ReadFront { tag: sess.tag, owner: sess.owner, swap, reply }).is_ok() {
            win.readback = Some((swap, win.presented, rx));
            JOBS_SENT.fetch_add(1, Ordering::Relaxed);
        }
        None
    }

    fn session_closed(&mut self, world: &mut World, sid: u32) {
        let _ = BOOT_SPLASH_SESSION.compare_exchange(sid, 0, Ordering::AcqRel, Ordering::Acquire);
        exec::free_session(world, sid);
        self.worker.want(sid, false, false);
        lock(&INFO).remove(&sid);
        // Everything it holds goes with its channel, in one job after those it already sent.
        // Jobs it had not sent yet made nothing.
        if let Some(sess) = self.sess.remove(&sid) {
            sess.budget.host_bytes.store(0, Ordering::Release);
            self.closing.push_back(Job::Close { tag: sess.tag, owner: sess.owner });
        }
        self.flush(world, sid);
    }

    fn before_exit(&mut self) {
        for (_, sess) in std::mem::take(&mut self.sess) {
            sess.budget.host_bytes.store(0, Ordering::Release);
            self.closing.push_back(Job::Close { tag: sess.tag, owner: sess.owner });
        }
        for job in self.closing.drain(..).chain([Job::Stop]) {
            if self.worker.jobs.send(job).is_err() {
                break;
            }
        }
        if let Some(thread) = self.worker.thread.take() {
            let _ = thread.join();
        }
        if let Some(interrupt) = self.worker.interrupt.take() {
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
        let (depth, bgra) = match t.format {
            format::RGBA8 | format::RGBA32F => (false, false),
            format::BGRA8 => (false, true),
            format::DEPTH32F => (true, false),
            other => return Err(format!("texture format {other}: this backend has RGBA8, BGRA8, sampled RGBA32F and DEPTH32F")),
        };
        if t.w == 0 || t.h == 0 || t.w > MAX_SURFACE_DIM || t.h > MAX_SURFACE_DIM {
            return Err(format!("a {}x{} texture: no size, or past {MAX_SURFACE_DIM} texels", t.w, t.h));
        }
        if t.depth > 1 || t.mips > 1 || t.usage & (usage::ARRAY | usage::VOLUME | usage::STORAGE | usage::SHARED) != 0 {
            return Err("a texture with layers, mips, storage use or sharing: not on this backend yet".into());
        }
        let sampled = t.usage & usage::SAMPLED != 0;
        let float = t.format == format::RGBA32F;
        if float && (!sampled || t.usage & usage::RENDER_TARGET != 0) {
            return Err("RGBA32F requires a sampled-only texture".into());
        }
        if depth && sampled {
            return Err("a sampled depth texture: not on this backend yet".into());
        }
        let bytes = if depth { Surface3d::depth_bytes(t.w, t.h, 1) } else { u64::from(texture_pitch(t.w, float)) * u64::from(t.h) };
        t.bytes = bytes;
        let sess = self.sess_mut(s.id);
        let (tag, owner) = (sess.tag, sess.owner);
        let index = sampled.then(|| sess.tic.take());
        sess.issue(Job::Store { tag, owner, key: Key::Tex(id), bytes, tic: index.map(|index| TicEntry { index, w: t.w, h: t.h, float }) });
        let source = Arc::new(AtlasSource { w: t.w, h: t.h, float, state: Mutex::new(AtlasState { store: Store::Queued, recorded: 0, submitted: 0, fence: 0 }) });
        sess.tex.insert(id, Tex { w: t.w, h: t.h, depth, bgra, float, source, retiring: false, store: Store::Queued, tic: index });
        Ok(())
    }

    fn texture_update(&mut self, s: &mut Session, id: Id, _t: &TextureObj, mip: u16, rect: [u32; 4], _layer: u32, data: &[u8]) {
        let sess = self.sess_mut(s.id);
        let Some(t) = sess.tex.get(&id) else { return };
        let [x, y, w, h] = rect;
        // The rectangle is checked inside the texture before any size is made from it.
        let bpp = if t.float { 16 } else { 4 };
        let Some(len) = texture_rect_bytes(x, y, w, h, t.w, t.h, bpp, data.len()).filter(|_| !t.depth && mip == 0) else {
            s.bad();
            return;
        };
        let mut bytes = data[..len].to_vec();
        if t.bgra {
            bytes.chunks_exact_mut(4).for_each(|texel| texel.swap(0, 2));
        }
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
        if sid == HOST {
            for b in self.sess.values_mut().filter(|s| s.borrowed.contains_key(&(sid, id))) {
                b.push(Op::Unshare((sid, id)));
                (self.ctx.sessions)(b.tag.0, false);
            }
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
                None => sess.push(Op::Upload { dst: Dst::Buf(id), at: off, bytes: data.to_vec(), sent: 0 }),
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
        let bin = match NvDrawBinary::decode(blob.code) {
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
        let base = kind & !target::FLAGS;
        // A pick pass and a badge layer are answered, not drawn.
        let draws_window = base == target::WINDOW && kind & target::FLAGS == 0;
        let size = s.windows.get(sid, target).ok().map(|w| (w.val.geom[2].round().max(0.0) as u32, w.val.geom[3].round().max(0.0) as u32));
        // Resolve aliases while both tables are accessible. Frame records retain the atlas
        // generation, so a later alias change cannot redirect a queued draw.
        let mut sources = FastMap::default();
        for d in &view.draws[slice(p.draws, view.draws.len())?] {
            for alias in buffers::read_ids(view.arena, d.tex) {
                if let exec::LentState::Lent(r) = exec::lent_state(s, sid, alias) {
                    if r.child == HOST && r.window.is_none() {
                        if let Some(t) = self.sess.get(&HOST).and_then(|h| h.tex.get(&r.tex)).filter(|t| !t.retiring && t.tic.is_some()) {
                            sources.insert(alias, ((HOST, r.tex), t.source.clone()));
                        }
                    }
                }
            }
        }
        let sess = self.sess_mut(sid);
        let mut rec = FrameRec { pending_samples: Vec::new(), borrows: Vec::new(), target, kind, frame, window: false, passes: Vec::new(), draws: Vec::new(), ranges: Vec::new(), consts: Vec::new() };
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
                let mut sizes = Vec::with_capacity(pipe.bin.textures.len());
                let mut handles = Vec::with_capacity(pipe.bin.textures.len());
                let pending = rec.pending_samples.len();
                let before_borrows = rec.borrows.len();
                for slot in &pipe.bin.textures {
                    let id = ids.next().unwrap_or(Id::NONE);
                    let binding = match exec::lent_state(s, sid, id) {
                        exec::LentState::Lent(r) if !r.window.is_none() || r.child != HOST => {
                            println!("[hal-nv] LentRef window {:?}, owner {}: only HOST atlas textures can be sampled", r.window, r.child);
                            break;
                        }
                        exec::LentState::Lent(_) => sources.get(&id).map(|(key, src)| {
                            let b = sess.borrowed.entry(*key).or_insert_with(|| Borrow { source: src.clone(), store: Store::Queued, tic: Some(sess.tic.take()), attempt: None });
                            let update = lock(&src.state).recorded;
                            let i = rec.borrows.iter().position(|b| b.key == *key).unwrap_or_else(|| {
                                rec.borrows.push(FrameBorrow { key: *key, update, tried: false, ready: false });
                                rec.borrows.len() - 1
                            });
                            rec.pending_samples.push(Sample::Borrow(i));
                            (b.tic.unwrap_or(0), src.w, src.h, src.float)
                        }),
                        exec::LentState::Own => match sess.tex.get(&id).filter(|t| !t.retiring) {
                            Some(t) if matches!(t.store, Store::Failed) => break,
                            Some(t) => t.tic.map(|index| {
                                if matches!(t.store, Store::Queued) { rec.pending_samples.push(Sample::Local(id)); }
                                (index, t.w, t.h, t.float)
                            }),
                            None => None,
                        },
                        exec::LentState::Dead => None,
                    };
                    let (index, w, h, float) = binding.unwrap_or((0, 1, 1, false));
                    if index == 0 {
                        match sess.zero {
                            Store::Failed => break,
                            Store::Queued => rec.pending_samples.push(Sample::Local(Id::NONE)),
                            Store::Ready { .. } => {}
                        }
                    }
                    if float && slot.filter != TscFilter::Point {
                        if !pipe.refused_linear_float {
                            pipe.refused_linear_float = true;
                            let label = s.strings.get(&pipe.label).map_or("unlabelled", String::as_str);
                            println!("[hal-nv] session {sid} pipeline {label} {:?}, sampler {}: RGBA32F with linear filtering refused", d.pipeline, slot.name);
                        }
                        rec.pending_samples.truncate(pending);
                        rec.borrows.truncate(before_borrows);
                        s.bad();
                        s.stats.skipped_draws += 1;
                        continue 'draw;
                    }
                    sizes.push([w as f32, h as f32]);
                    handles.push(tic::handle(index, sampler_index(slot.filter, slot.address)));
                }
                let bank = (handles.len() == pipe.bin.textures.len()).then(|| pipe.bin.pack_bank(&pipe.copies, &from, &handles, &sizes).ok()).flatten();
                let Some(bank) = bank else {
                    rec.pending_samples.truncate(pending);
                    rec.borrows.truncate(before_borrows);
                    s.stats.skipped_draws += 1;
                    s.stale();
                    continue;
                };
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
                    rec.consts.extend_from_slice(&bank);
                }
                rec.draws.push(DrawRec { pending_samples: (pending, rec.pending_samples.len()), pipeline: d.pipeline, vb: d.vb, ib: d.ib, index: d.index, inst: d.inst, ranges: (runs, rec.ranges.len()), bank: (at, bank.len()), scissor: d.scissor, flags: d.flags });
            }
            rec.passes.push(PassRec { color: pass.color, depth: pass.depth, load: pass.load, clear: pass.clear, clear_depth: pass.clear_depth, viewport: pass.viewport, draws: (first, rec.draws.len()) });
        }
        s.stats.frames += 1;
        let (tag, owner) = (sess.tag, sess.owner);
        // The window's swap chain, made at its first frame and again when its size changed.
        if let (true, Some((w, h))) = (rec.window, size) {
            if !sess.win.get(&target).is_some_and(|win| (win.w, win.h) == (w, h)) {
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
                let screen_scratch = if BOOT_SPLASH_SESSION.load(Ordering::Acquire) != 0 && sid != HOST {
                    if let Some(Some((mw, mh, fmt))) = section(|st| {
                        st.screen_mode()
                            .filter(|&(mw, mh, _)| (mw, mh) == (w, h) && st.screen_window_owner() != Some(owner))
                    }) {
                        sess.issue(Job::Store {
                            tag,
                            owner,
                            key: Key::ScreenScratch(target, mw, mh),
                            bytes: Surface3d::color_bytes(mw, mh, fmt),
                            tic: None,
                        });
                        Some(Store::Queued)
                    } else {
                        None
                    }
                } else {
                    None
                };
                sess.win.insert(target, Win { w, h, swap: Store::Queued, screen_scratch, old, presented: 0, readback: None });
            }
        }
        let need = rec.consts.len() as u64;
        if need > sess.consts_asked {
            let cap = need.next_power_of_two().max(CONSTS_FIRST);
            sess.consts_asked = cap;
            sess.issue(Job::Store { tag, owner, key: Key::Consts(cap), bytes: cap, tic: None });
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
        self.sess_mut(sid).push(Op::Drop(Dst::Win(id)));
    }
}

// These gates run in the image with the same bridge, IRQ and owner scheduler as the backend.
pub(crate) fn checked_op(name: &str, op: HalOp) -> Result<HalOut, String> {
    let tx = nv_bridge::transport().ok_or("gate has no GPU transport")?;
    let mut task = HalTask::new(op);
    loop {
        let (irq, seq, wait) = {
            let mut guard = nv_bridge::bridge();
            let st = guard.as_mut().ok_or("gate has no GPU bridge")?;
            let irq = st.fence_irq();
            let seq = tx.irq_seq(irq).map_err(|e| format!("{name}: {e}"))?;
            let before = st.fence_waits();
            let step = st.hal_step(&mut task);
            crate::ensure(before == st.fence_waits(), || format!("{name} waited with the bridge locked"))?;
            match step.map_err(|e| format!("{name}: {e}"))? {
                Step::Done(out) => return Ok(out),
                Step::Wait(w) if !matches!(st.wait_reached(&w), Ok(false)) => continue,
                Step::Wait(w) => (irq, seq, w),
            }
        };
        let left = wait.deadline_ms.saturating_sub(tx.monotonic_ns() / 1_000_000);
        if left > 0 {
            let _ = tx.wait_irq(irq, seq, left.min(u64::from(u32::MAX)) as u32);
        }
    }
}

fn hal_step_never_waits_for_any_op(a: u64, b: u64) -> Result<(), String> {
    for owner in [a, b] {
        let opened = checked_op("Open", HalOp::Open { owner })?;
        crate::ensure(matches!(opened, HalOut::Opened(_)), || "Open returned no channel".into())?;
    }
    let HalOut::Alloc(handle, ptr) = checked_op("Alloc", HalOp::Alloc { owner: a, bytes: 32, kind: AllocKind::SampledTexture })? else {
        return Err("Alloc returned no address".into());
    };
    checked_op("Write", HalOp::Write { owner: a, handle: handle.into(), at: 4, bytes: vec![1, 3, 5, 7] })?;
    let invalid = HalOp::Write { owner: a, handle: (1u64 << 32) | u64::from(handle), at: 0, bytes: Vec::new() };
    crate::ensure(checked_op("out-of-range handle", invalid).is_err(), || "a wide handle aliased another allocation".into())?;
    let shared = checked_op("Share", HalOp::Share { owner: b, from: a, handle: handle.into() })?;
    crate::ensure(matches!(shared, HalOut::Shared(x) if x == ptr), || "Share mapped a different allocation".into())?;
    checked_op("Free", HalOp::Free { owner: a, handle: handle.into() })?;
    let used = |owner| nv_bridge::bridge().as_ref().and_then(|st| st.hal_budget(owner)).map(|(_, used)| used);
    crate::ensure(used(a).is_some_and(|bytes| bytes > 0), || "Free released pages that another owner still maps".into())?;
    checked_op("Unshare", HalOp::Unshare { owner: b, handle: handle.into() })?;
    crate::ensure(used(a) == Some(0), || "the final Unshare retained the retired source pages".into())?;
    let code = checked_op("Code", HalOp::Code { owner: b, vertex: vec![0; 16], fragment: vec![0; 16] })?;
    crate::ensure(matches!(code, HalOut::Code([v, f]) if v != f), || "Code returned no separate stage images".into())?;
    let HalOut::Swap(swap) = checked_op("Swap", HalOp::Swap { owner: b, w: 1, h: 1 })? else { return Err("Swap returned no chain".into()) };
    {
        let mut guard = nv_bridge::bridge();
        let st = guard.as_mut().ok_or("gate lost the bridge")?;
        let completed = st.hal_poll(b).ok_or("gate lost the rendering channel")?.0;
        crate::ensure(st.swap_commit(b, swap, completed) == Ok(true), || "could not present the cleared swap buffer".into())?;
    }
    let front = checked_op("ReadFront", HalOp::ReadFront { owner: b, swap: swap.into() })?;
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
    let atlas = Arc::new(AtlasSource { w: 1, h: 1, float: false,
        state: Mutex::new(AtlasState { store: source, recorded: 1, submitted: 1, fence: 0 }) });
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
    let mut rec = FrameRec { target: id, kind: target::WINDOW, frame: 0, window: true, passes: vec![pass],
        draws: vec![draw(0, (0, 1)), draw(3, (1, 1))], pending_samples: vec![Sample::Borrow(0)],
        borrows: vec![FrameBorrow { key, update: 1, tried: false, ready: false }], ranges: Vec::new(), consts: Vec::new() };
    let back = Surface3d::color(GpuPtr(8192), 1, 1, SurfaceFormat::Rgba8).map_err(|e| e.to_string())?;
    for frame in 1..=2 {
        rec.frame = frame;
        crate::ensure(sess.prepare_borrows(st, &mut rec), || "failed borrow held the frame".into())?;
        let words = sess.encode(&rec, Some(&back), GpuPtr(0));
        let first: Vec<_> = makepad_os_nv::pushbuf::decode_methods(&words)?.into_iter()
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
                                  tic: Some(TicEntry { index: 0, w: 1, h: 1, float: false }) });
    scheduler.accept(Job::Free { tag: tb, owner: b, handles: vec![pool], swaps: Vec::new(), tic: None });
    let tx = nv_bridge::transport().ok_or("gate lost the transport")?;
    let mut answers = Vec::new();
    while answers.len() < 2 {
        let (irq, seq, remaining) = {
            let mut guard = nv_bridge::bridge();
            let st = guard.as_mut().ok_or("gate lost the bridge")?;
            let irq = st.fence_irq();
            let seq = tx.irq_seq(irq).map_err(|e| e.to_string())?;
            answers.extend(scheduler.turn(Some(st)));
            crate::ensure(scheduler.active.contains_key(&a), || "the held owner completed before its deadline".into())?;
            if scheduler.ready() || answers.len() >= 2 { continue }
            let w = scheduler.active.get(&b).and_then(|b| b.waiting).ok_or("the ready owner stopped progressing")?;
            if !matches!(st.wait_reached(&w), Ok(false)) { continue }
            (irq, seq, w.deadline_ms.saturating_sub(tx.monotonic_ns() / 1_000_000))
        };
        if remaining > 0 { let _ = tx.wait_irq(irq, seq, remaining.min(u64::from(u32::MAX)) as u32); }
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
    check_resolve_blend_matrix()?;
    let (a, b) = (0x6e02_0000_0000_0001, 0x6e02_0000_0000_0002);
    let checked = hal_step_never_waits_for_any_op(a, b)
        .and_then(|()| share_expiry_keeps_host_and_peer(a, b))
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
