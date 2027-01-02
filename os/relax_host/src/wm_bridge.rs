//! The window manager's seam in the image: the surfaces apps draw into, the input queue, and
//! the composited frame.
//!
//! - **Surfaces.** Up to `MAX_SURFACES`, each owned by the domain that made it (its static
//!   block's base, `relax_domain_base()`, which a program cannot forge). Each slot has two
//!   pixel buffers at fixed addresses of one arena reserved from the kernel (`vm_map_anon`):
//!   frames come only where a buffer is drawn, and a destroyed or resized surface gives every
//!   frame and page table back (`PAL_MAP_DECOMMIT`). A slot used again lands on the same
//!   addresses, so its page tables are the same as before: a crashing app's window leaves the
//!   free frame count exactly where it was. The back buffer is the one the owner draws into
//!   (or `mkp_wm_surface_blit`s into, the checked copy for untrusted code), the front buffer the
//!   one `commit` copies the dirty rectangle into. The back buffer never moves, and the window
//!   manager only ever gets a copy of the front buffer (`mkp_wm_read_surface_front`), made
//!   under the pool's lock: a surface destroyed by a crash is never read after it is gone.
//! - **Events.** Each surface has a fixed ring of 64 events the window manager dispatches into
//!   and its owner polls, sleeping on a futex word of its own.
//! - **Input.** `INPUT_TO_WM` takes events (screen pixels) from any thread: the window
//!   manager's virtio-input pump, and Slice 2C's remote desktop server. A push wakes the window
//!   manager's one work counter, as a commit or a surface made or gone does.
//! - **The frame.** `mkp_wm_present_frame` copies the window manager's cursor-free frame into
//!   `COMPOSITED_FB` (what a remote desktop reads, `mkp_wm_wait_frame`), then writes the dirty
//!   rectangle and the cursor to the screen, and only then counts the frame and wakes the
//!   readers: whoever sees a frame number sees its pixels on the screen.
//!
//! Cost: a commit copies its dirty rectangle once; a read copies the surface once; a present
//! copies the dirty rectangle twice (frame, screen) plus the cursor's 12x18. No allocation on
//! any of these paths.

use crate::ipc::{self, MpscChannel};
#[path = "clipboard_bridge.rs"]
pub mod clipboard_bridge;
use makepad_os_core::abi::{
    select_return_os, KernelPalTable, PixelFormat, PAL_MAP_DECOMMIT, PAL_MAP_FIXED, PAL_PROT_READ,
    PAL_PROT_WRITE,
};
use makepad_os_relax_host::perf_telemetry::{frame_latency, FrameLatencySample};
use makepad_os_std_shim as shim;
use relax_compiler::domain;
use crate::nv_bridge::{self, WmComposeOp, WmSrc, WM_OP_BLIT_CHROME, WM_OP_BLIT_SURFACE, WM_OP_FILL};
use std::cell::RefCell;
use std::sync::atomic::{fence, AtomicBool, AtomicPtr, AtomicU32, AtomicU64, Ordering};
use std::sync::{Mutex, MutexGuard};

// --- the C ABI, as `os/wm/src/surface.rs` has it -----------------------------------

#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct WmRect {
    pub x: i32,
    pub y: i32,
    pub w: u32,
    pub h: u32,
}

#[repr(C)]
#[derive(Clone, Copy, Debug, Default)]
#[allow(dead_code)] // the C ABI: the programs read these fields
pub struct WmSurfaceDesc {
    pub surface_id: u32,
    pub width: u32,
    pub height: u32,
    pub stride: u32,
    pub back_ptr: u64,
    pub generation: u64,
}

pub use makepad_os_core::abi::wm::WmInputEvent;

#[repr(C)]
#[derive(Clone, Copy, Debug, Default)]
#[allow(dead_code)] // the C ABI: the programs read these fields
pub struct WmFrameSnapshot {
    pub width: u32,
    pub height: u32,
    pub frame_seq: u64,
    pub built_ns: u64,
    pub dirty: WmRect,
    pub cursor_x: u16,
    pub cursor_y: u16,
    pub cursor_shape: u8,
    pub cursor_visible: u8,
    pub _pad: [u8; 2],
}

const _: () = assert!(std::mem::size_of::<WmFrameSnapshot>() == 48 && std::mem::size_of::<WmInputEvent>() == 24 && std::mem::size_of::<WmSurfaceDesc>() == 32);

/// One operation of a GPU scene (`WM_GPU_OP_*`; see `surface.rs` for what each field is).
#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct WmGpuOp {
    pub kind: u32,
    pub surface_id: u32,
    pub src_x: u32,
    pub src_y: u32,
    pub dst_x: u32,
    pub dst_y: u32,
    pub width: u32,
    pub height: u32,
    pub color: u32,
    pub alpha: u32,
}

/// What a GPU scene is: its size, its topology's hash, its dirty rectangle and the cursor (screen
/// pixels).
#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
#[allow(dead_code)] // the C ABI: the window manager fills it in
pub struct WmGpuFrameDesc {
    pub width: u32,
    pub height: u32,
    pub topology_hash: u64,
    pub dirty: WmRect,
    pub cursor_x: u16,
    pub cursor_y: u16,
    pub cursor_shape: u8,
    pub cursor_visible: u8,
    pub _pad: [u8; 2],
}

/// The GPU compositor's counts (`mkp_wm_gpu_stats`).
#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
#[allow(dead_code)] // the C ABI: the window manager reads these fields
pub struct WmGpuStats {
    pub frames_composed: u64,
    pub graph_replays: u64,
    pub graph_rebuilds: u64,
    pub doorbells: u64,
    pub gpu_surface_blits: u64,
    pub blend_dispatches: u64,
    pub fill_dispatches: u64,
    pub vram_live_allocs: u64,
}

const _: () = assert!(std::mem::size_of::<WmGpuOp>() == 40 && std::mem::size_of::<WmGpuFrameDesc>() == 40 && std::mem::size_of::<WmGpuStats>() == 64);

/// The most operations one scene holds (`WM_GPU_MAX_OPS`).
const WM_GPU_MAX_OPS: usize = 128;

impl WmRect {
    fn right(&self) -> i64 {
        self.x as i64 + self.w as i64
    }

    fn bottom(&self) -> i64 {
        self.y as i64 + self.h as i64
    }

    fn is_empty(&self) -> bool {
        self.w == 0 || self.h == 0
    }

    /// The overlap of both; 0 x 0 when there is none.
    fn intersect(&self, other: WmRect) -> WmRect {
        let (x0, y0) = ((self.x as i64).max(other.x as i64), (self.y as i64).max(other.y as i64));
        let (x1, y1) = (self.right().min(other.right()), self.bottom().min(other.bottom()));
        if self.is_empty() || other.is_empty() || x1 <= x0 || y1 <= y0 {
            return WmRect::default();
        }
        WmRect { x: x0 as i32, y: y0 as i32, w: (x1 - x0) as u32, h: (y1 - y0) as u32 }
    }
}

// --- state ------------------------------------------------------------------------------------

pub const MAX_SURFACES: usize = 32;
/// Events a surface's queue holds; a full queue drops its oldest.
const EVENT_QUEUE: usize = 64;
const TITLE_MAX: usize = 64;
/// The largest width or height of a surface (supports up to 4K bare-metal monitors).
const MAX_DIM: u32 = 4096;
const PAGE: usize = 4096;
/// The addresses each buffer of a slot has: the largest surface, `MAX_DIM` x `MAX_DIM`.
const SLOT_SPAN: usize = MAX_DIM as usize * MAX_DIM as usize * 4;

const EPERM: i32 = 1;
const ENOENT: i32 = 2;
const EAGAIN: i32 = 11;
const ENODEV: i32 = 19;
const EINVAL: i32 = 22;
const ENOSPC: i32 = 28;
const ENOSYS: i32 = 38;

/// `surface::WM_SWITCH_OS_MAGIC`.
const WM_SWITCH_OS_MAGIC: u64 = 0x5357_4954_4348_4F53;
/// The first PAL with `reboot_mode`.
const PAL_REBOOT_VERSION: u32 = 11;

#[derive(Clone, Copy)]
struct Surface {
    /// 0: a free slot.
    id: u32,
    /// The owning domain's static block.
    owner: u64,
    /// When it was made, for the list's order.
    order: u64,
    width: u32,
    height: u32,
    front: u64,
    back: u64,
    /// Bytes of each mapping.
    map_len: usize,
    generation: u64,
    /// Committed since its last resize (or its start).
    fresh: bool,
    /// What it shows when its last commit was `commit_gpu`: its owner's VRAM buffer (the
    /// handle, its GPU address and the rows' pitch in bytes); 0 otherwise.
    gpu_handle: u32,
    gpu_va: u64,
    gpu_pitch: u32,
    title: [u8; TITLE_MAX],
    title_len: usize,
    events: [WmInputEvent; EVENT_QUEUE],
    ev_head: usize,
    ev_len: usize,
}

const FREE: Surface = Surface {
    id: 0,
    owner: 0,
    order: 0,
    width: 0,
    height: 0,
    front: 0,
    back: 0,
    map_len: 0,
    generation: 0,
    fresh: false,
    gpu_handle: 0,
    gpu_va: 0,
    gpu_pitch: 0,
    title: [0; TITLE_MAX],
    title_len: 0,
    events: [WmInputEvent { kind: 0, a: 0, b: 0, mods: 0, timestamp_ns: 0 }; EVENT_QUEUE],
    ev_head: 0,
    ev_len: 0,
};

struct Pool {
    slots: [Surface; MAX_SURFACES],
    next_id: u32,
    next_order: u64,
}

static SURFACES: Mutex<Pool> = Mutex::new(Pool { slots: [FREE; MAX_SURFACES], next_id: 1, next_order: 0 });
/// Per slot: counts what its owner's event wait must see (an event, the surface gone).
static EVENT_SEQ: [AtomicU32; MAX_SURFACES] = [const { AtomicU32::new(0) }; MAX_SURFACES];
/// The window manager's one work counter: commits, surfaces made or gone, resizes, input.
static WORK_SEQ: AtomicU32 = AtomicU32::new(0);
/// Input for the window manager, in screen pixels, from any thread.
pub static INPUT_TO_WM: MpscChannel<WmInputEvent, 256> = MpscChannel::new();

/// The composited frame and what the screen shows of the cursor.
struct Frame {
    /// The cursor-free mirror of the screen (`0x00RRGGBB`, rows `width` apart); 0 without a
    /// screen.
    fb: u64,
    width: u32,
    height: u32,
    /// The screen can be written (32 bits per pixel, a known format, mapped).
    gop_ok: bool,
    rgbx: bool,
    gop_stride: u32,
    /// Where the cursor is drawn on the screen now.
    cursor_drawn: Option<WmRect>,
    snapshot: WmFrameSnapshot,
}

static FRAME: Mutex<Frame> = Mutex::new(Frame { fb: 0, width: 0, height: 0, gop_ok: false, rgbx: false, gop_stride: 0, cursor_drawn: None, snapshot: ZERO_SNAPSHOT });
const ZERO_SNAPSHOT: WmFrameSnapshot = WmFrameSnapshot { width: 0, height: 0, frame_seq: 0, built_ns: 0, dirty: WmRect { x: 0, y: 0, w: 0, h: 0 }, cursor_x: 0, cursor_y: 0, cursor_shape: 0, cursor_visible: 0, _pad: [0; 2] };
/// Counts frames; `wait_frame` sleeps on it.
static FRAME_WORD: AtomicU32 = AtomicU32::new(0);
static PAL: AtomicPtr<KernelPalTable> = AtomicPtr::new(std::ptr::null_mut());
/// The addresses of every slot's two buffers, reserved once (`MAX_SURFACES * 2 * SLOT_SPAN`
/// bytes, frames only where drawn).
static ARENA: AtomicU64 = AtomicU64::new(0);

fn pal() -> &'static KernelPalTable {
    unsafe { &*PAL.load(Ordering::Acquire) }
}

fn pool() -> MutexGuard<'static, Pool> {
    SURFACES.lock().unwrap_or_else(|e| e.into_inner())
}

static FRAME_ACTIVE: AtomicBool = AtomicBool::new(false);

fn frame() -> MutexGuard<'static, Frame> {
    FRAME.lock().unwrap_or_else(|e| e.into_inner())
}

/// Only the direct KVM selftest has a RAM framebuffer. Never mirror a physical
/// PCI aperture. Real desktops capture the completed scanout through the encoder.
pub(crate) fn mirror_gop_if_active() {
    if !FRAME_ACTIVE.load(Ordering::Acquire) { return }
    let table = pal();
    if table.boot_flags & makepad_os_core::abi::BOOT_FLAG_KVM == 0 { return }
    {
        let mut st = frame();
        if st.fb == 0 || !st.gop_ok { return }
        let (w, h) = (st.width as usize, st.height as usize);
        // SAFETY: init validated the framebuffer extent and allocated a disjoint
        // packed mirror. The GOP writer and FRAME locks protect the two buffers.
        let pixels = unsafe { std::slice::from_raw_parts_mut(st.fb as *mut u32, w * h) };
        for (y, row) in pixels.chunks_exact_mut(w).enumerate() {
            let at = y * st.gop_stride as usize;
            // SAFETY: the direct VM's firmware framebuffer is guest RAM with
            // at least width words on each row, and the writer is still held.
            unsafe { std::ptr::copy_nonoverlapping((table.fb_va as *const u32).add(at), row.as_mut_ptr(), w) };
        }
        for pixel in pixels { *pixel = from_gop(*pixel, st.rgbx); }
        st.snapshot.frame_seq += 1;
        st.snapshot.built_ns = (table.monotonic_ns)();
        st.snapshot.dirty = WmRect { x: 0, y: 0, w: st.width, h: st.height };
        FRAME_WORD.fetch_add(1, Ordering::SeqCst);
    }
    (table.futex_wake)(FRAME_WORD.as_ptr(), u32::MAX);
}

fn bump(word: &AtomicU32) {
    word.fetch_add(1, Ordering::SeqCst);
    (pal().futex_wake)(word.as_ptr(), u32::MAX);
}

fn bump_work() {
    bump(&WORK_SEQ);
}

/// The calling program's domain (its static block): what owns a surface.
fn caller() -> u64 {
    domain::relax_domain_base()
}

fn stopping() -> bool {
    ipc::STOP_DOMAINS.load(Ordering::SeqCst)
}

/// Nanoseconds left until `deadline`, or None when it has passed.
fn left_ns(deadline: u64) -> Option<i64> {
    let now = (pal().monotonic_ns)();
    (deadline > now).then(|| (deadline - now).min(i64::MAX as u64) as i64)
}

/// Bytes of the mappings of a `w` x `h` buffer.
fn buffer_len(w: u32, h: u32) -> usize {
    (w as usize * h as usize * 4).div_ceil(PAGE) * PAGE
}

/// The front and back buffer addresses of slot `at`: fixed places in the arena, so a slot's
/// buffers (and the page tables under them) are where they were the last time it was used.
fn slot_buffers(at: usize) -> (u64, u64) {
    let arena = ARENA.load(Ordering::Acquire);
    (arena + (2 * at * SLOT_SPAN) as u64, arena + ((2 * at + 1) * SLOT_SPAN) as u64)
}

/// Gives the frames of both buffers back to the kernel (and the page tables that held only
/// them); the addresses stay reserved, and a page touched again is a fresh zeroed one. Called
/// under the pool's lock, so the slot is not reused before its frames are gone.
fn decommit_buffers(front: u64, back: u64, len: usize) {
    if len != 0 && front != 0 {
        let map = pal().vm_map_anon;
        map(front, len, PAL_PROT_READ | PAL_PROT_WRITE, PAL_MAP_FIXED | PAL_MAP_DECOMMIT);
        map(back, len, PAL_PROT_READ | PAL_PROT_WRITE, PAL_MAP_FIXED | PAL_MAP_DECOMMIT);
    }
}

fn find(pool: &Pool, id: u32) -> Option<usize> {
    if id == 0 {
        return None;
    }
    pool.slots.iter().position(|s| s.id == id)
}

/// The slot of surface `id` if the caller owns it; the error number otherwise.
fn find_owned(pool: &Pool, id: u32) -> Result<usize, i32> {
    let at = find(pool, id).ok_or(-ENOENT)?;
    if pool.slots[at].owner != caller() {
        return Err(-EPERM);
    }
    Ok(at)
}

fn desc_of(s: &Surface, with_back: bool) -> WmSurfaceDesc {
    WmSurfaceDesc { surface_id: s.id, width: s.width, height: s.height, stride: s.width, back_ptr: if with_back { s.back } else { 0 }, generation: s.generation }
}

/// The title as given, cut to `TITLE_MAX` bytes on a character boundary.
fn copy_title(src: &[u8]) -> ([u8; TITLE_MAX], usize) {
    let mut len = src.len().min(TITLE_MAX);
    while len > 0 && std::str::from_utf8(&src[..len]).is_err() {
        len -= 1;
    }
    let mut title = [0u8; TITLE_MAX];
    title[..len].copy_from_slice(&src[..len]);
    (title, len)
}

/// Copies the rows of `rect` from one `stride`-wide buffer to another.
unsafe fn copy_rect(src: u64, dst: u64, stride: u32, rect: WmRect) {
    for row in rect.y as usize..rect.y as usize + rect.h as usize {
        let at = row * stride as usize + rect.x as usize;
        std::ptr::copy_nonoverlapping((src as *const u32).add(at), (dst as *mut u32).add(at), rect.w as usize);
    }
}

// --- setup and the image's own view ------------------------------------------------------------

/// Registers the functions the window manager and the apps find by name, and maps the
/// composited frame. Before the programs are compiled.
pub fn init(table: &'static KernelPalTable) -> Result<(), String> {
    PAL.store(table as *const KernelPalTable as *mut KernelPalTable, Ordering::Release);
    {
        let fb = &table.fb;
        let mut st = frame();
        let stride_ok = fb.stride_pixels >= fb.width && u64::from(fb.stride_pixels) * u64::from(fb.height) * 4 <= fb.size;
        let format = PixelFormat::from_u32(fb.format);
        if fb.present == 1 && fb.width > 0 && fb.height > 0 {
            let len = (fb.width as usize * fb.height as usize * 4).div_ceil(PAGE) * PAGE;
            let mirror = (table.vm_map_anon)(0, len, PAL_PROT_READ | PAL_PROT_WRITE, 0);
            if mirror == 0 {
                return Err(format!("no memory for the {}x{} composited frame", fb.width, fb.height));
            }
            st.fb = mirror;
            st.width = fb.width;
            st.height = fb.height;
            st.gop_ok = fb.bpp == 32 && table.fb_va != 0 && stride_ok && format != PixelFormat::Unknown;
            st.rgbx = format == PixelFormat::Rgbx8888;
            st.gop_stride = fb.stride_pixels;
            st.snapshot.width = fb.width;
            st.snapshot.height = fb.height;
            FRAME_ACTIVE.store(true, Ordering::Release);
        }
    }
    INPUT_TO_WM.clear();
    if ARENA.load(Ordering::Acquire) == 0 {
        let arena = (table.vm_map_anon)(0, MAX_SURFACES * 2 * SLOT_SPAN, PAL_PROT_READ | PAL_PROT_WRITE, 0);
        if arena == 0 {
            return Err(format!("no addresses for the surfaces' {} MiB of buffers", (MAX_SURFACES * 2 * SLOT_SPAN) >> 20));
        }
        ARENA.store(arena, Ordering::Release);
    }
    let symbols: [(&'static str, usize); 29] = [
        ("mkp_wm_screen_info", mkp_wm_screen_info as *const () as usize),
        ("mkp_wm_surface_create", mkp_wm_surface_create as *const () as usize),
        ("mkp_wm_surface_resize", mkp_wm_surface_resize as *const () as usize),
        ("mkp_wm_surface_commit", mkp_wm_surface_commit as *const () as usize),
        ("mkp_wm_surface_blit", mkp_wm_surface_blit as *const () as usize),
        ("mkp_wm_surface_destroy", mkp_wm_surface_destroy as *const () as usize),
        ("mkp_wm_poll_event", mkp_wm_poll_event as *const () as usize),
        ("mkp_wm_wait_work", mkp_wm_wait_work as *const () as usize),
        ("mkp_wm_pop_global_input", mkp_wm_pop_global_input as *const () as usize),
        ("mkp_wm_dispatch_event", mkp_wm_dispatch_event as *const () as usize),
        ("mkp_wm_list_surfaces", mkp_wm_list_surfaces as *const () as usize),
        ("mkp_wm_read_surface_front", mkp_wm_read_surface_front as *const () as usize),
        ("mkp_wm_present_frame", mkp_wm_present_frame as *const () as usize),
        ("mkp_wm_wait_frame", mkp_wm_wait_frame as *const () as usize),
        ("mkp_input_inject", mkp_input_inject as *const () as usize),
        ("mkp_input_poll_events", table.input_poll_events as *const () as usize),
        ("mkp_getrandom", table.getrandom as *const () as usize),
        ("mkp_wall_clock_secs", table.wall_clock_secs as *const () as usize),
        ("mkp_monotonic_ns", table.monotonic_ns as *const () as usize),
        ("mkp_wm_gpu_available", mkp_wm_gpu_available as *const () as usize),
        ("mkp_wm_surface_commit_gpu", mkp_wm_surface_commit_gpu as *const () as usize),
        ("mkp_wm_gpu_present_scene", mkp_wm_gpu_present_scene as *const () as usize),
        ("mkp_wm_gpu_stats", mkp_wm_gpu_stats as *const () as usize),
        ("mkp_wm_take_event_bytes", mkp_wm_take_event_bytes as *const () as usize),
        ("mkp_wm_clipboard_set", mkp_wm_clipboard_set as *const () as usize),
        ("mkp_wm_clipboard_read", mkp_wm_clipboard_read as *const () as usize),
        ("mkp_wm_set_keyboard_layout", mkp_wm_set_keyboard_layout as *const () as usize),
        ("mkp_wm_return_os", mkp_wm_return_os as *const () as usize),
        ("mkp_wm_switch_os", mkp_wm_switch_os as *const () as usize),
    ];
    for (name, addr) in symbols {
        if !shim::register_host_symbol(name, addr) {
            return Err(format!("no place left to register the host function {name}"));
        }
    }
    // The host API names the GPU's functions too: they answer -ENODEV until a GPU is up.
    nv_bridge::register_gpu_symbols()
}

/// A surface as the image's checks see it (no pixels, no allocation).
#[derive(Clone, Copy, Debug)]
pub struct SurfaceInfo {
    pub id: u32,
    pub owner: u64,
    pub width: u32,
    pub height: u32,
    pub generation: u64,
    /// Committed since its last resize.
    pub fresh: bool,
    /// The VRAM buffer it shows (`commit_gpu`); 0: its committed pixels.
    pub gpu_handle: u32,
    pub title: [u8; TITLE_MAX],
    pub title_len: usize,
}

impl SurfaceInfo {
    pub const EMPTY: SurfaceInfo = SurfaceInfo { id: 0, owner: 0, width: 0, height: 0, generation: 0, fresh: false, gpu_handle: 0, title: [0; TITLE_MAX], title_len: 0 };

    pub fn title(&self) -> &str {
        std::str::from_utf8(&self.title[..self.title_len]).unwrap_or("?")
    }
}

/// The surfaces there are, oldest first, into `out`; how many.
pub fn snapshot_surfaces(out: &mut [SurfaceInfo; MAX_SURFACES]) -> usize {
    let pool = pool();
    let mut n = 0;
    for s in pool.slots.iter().filter(|s| s.id != 0) {
        out[n] = SurfaceInfo { id: s.id, owner: s.owner, width: s.width, height: s.height, generation: s.generation, fresh: s.fresh, gpu_handle: s.gpu_handle, title: s.title, title_len: s.title_len };
        n += 1;
    }
    let order_of = |id: u32| pool.slots.iter().find(|s| s.id == id).map_or(0, |s| s.order);
    out[..n].sort_unstable_by_key(|info| order_of(info.id));
    n
}

pub fn surface_count() -> usize {
    pool().slots.iter().filter(|s| s.id != 0).count()
}

/// Destroys every surface of the domain `owner` (its program crashed or ended; its threads are
/// joined); returns how many there were. The window manager hears of it and tiles again.
pub fn destroy_domain_surfaces(owner: u64) -> usize {
    let mut n = 0;
    {
        let mut pool = pool();
        for (at, s) in pool.slots.iter_mut().enumerate() {
            if s.id != 0 && s.owner == owner {
                let sid = s.id;
                decommit_buffers(s.front, s.back, s.map_len);
                n += 1;
                *s = FREE;
                EVENT_SEQ[at].fetch_add(1, Ordering::SeqCst);
                clipboard_bridge::clear_surface(sid);
            }
        }
    }
    if n > 0 {
        for word in &EVENT_SEQ {
            (pal().futex_wake)(word.as_ptr(), u32::MAX);
        }
        bump_work();
    }
    n
}

/// Wakes every wait of this file (after `ipc::stop_domains`, so each sees the stop).
pub fn wake_all() {
    for word in &EVENT_SEQ {
        bump(word);
    }
    bump(&WORK_SEQ);
    bump(&FRAME_WORD);
}

/// The number of the newest frame presented.
pub fn frame_seq() -> u64 {
    frame().snapshot.frame_seq
}

/// Sleeps until a frame newer than `last` is presented or `timeout_ms` passes; returns the
/// newest frame's number.
pub fn wait_frame_after(last: u64, timeout_ms: u64) -> u64 {
    let deadline = (pal().monotonic_ns)().saturating_add(timeout_ms * 1_000_000);
    loop {
        let word = FRAME_WORD.load(Ordering::SeqCst);
        let seq = frame_seq();
        if seq != last {
            return seq;
        }
        let Some(left) = left_ns(deadline) else { return seq };
        (pal().futex_wait)(FRAME_WORD.as_ptr(), word, left);
    }
}

/// The composited frame's pixel at `(x, y)`, `0x00RRGGBB`.
pub fn composited_pixel(x: u32, y: u32) -> Option<u32> {
    let st = frame();
    if st.fb == 0 || x >= st.width || y >= st.height {
        return None;
    }
    Some(unsafe { (st.fb as *const u32).add(y as usize * st.width as usize + x as usize).read() })
}

/// The screen's pixel at `(x, y)`, as `0x00RRGGBB`.
pub fn gop_pixel(x: u32, y: u32) -> Option<u32> {
    let st = frame();
    if !st.gop_ok || x >= st.width || y >= st.height {
        return None;
    }
    let raw = unsafe { (pal().fb_va as *const u32).add(y as usize * st.gop_stride as usize + x as usize).read_volatile() };
    Some(from_gop(raw, st.rgbx))
}

fn to_gop(rgb: u32, rgbx: bool) -> u32 {
    if rgbx {
        (rgb & 0xff) << 16 | (rgb & 0xff00) | (rgb >> 16) & 0xff
    } else {
        rgb & 0x00FF_FFFF
    }
}

fn from_gop(raw: u32, rgbx: bool) -> u32 {
    to_gop(raw, rgbx) & 0x00FF_FFFF
}

// --- the apps' functions -----------------------------------------------------------------------

/// The screen's size. 0, or `-ENODEV` without a screen.
extern "C" fn mkp_wm_screen_info(out_w: *mut u32, out_h: *mut u32) -> i32 {
    let (w, h) = {
        let st = frame();
        (st.width, st.height)
    };
    if w == 0 {
        return -ENODEV;
    }
    unsafe {
        if !out_w.is_null() {
            out_w.write(w);
        }
        if !out_h.is_null() {
            out_h.write(h);
        }
    }
    0
}

/// A new surface `w` x `h` owned by the calling domain, titled by the `title_len` bytes at
/// `title_ptr`; `*out` describes it (with its back buffer). 0, or a negative errno.
extern "C" fn mkp_wm_surface_create(title_ptr: *const u8, title_len: usize, w: u32, h: u32, out: *mut WmSurfaceDesc) -> i32 {
    if out.is_null() || w == 0 || h == 0 || w > MAX_DIM || h > MAX_DIM || title_len > 4096 || (title_len > 0 && title_ptr.is_null()) {
        return -EINVAL;
    }
    let owner = caller();
    if owner == 0 {
        return -EPERM; // not a program's thread
    }
    let given: &[u8] = if title_len == 0 { &[] } else { unsafe { std::slice::from_raw_parts(title_ptr, title_len) } };
    let (title, title_len) = copy_title(given);
    let map_len = buffer_len(w, h);
    let desc = {
        let mut pool = pool();
        let Some(at) = pool.slots.iter().position(|s| s.id == 0) else { return -ENOSPC };
        // The slot's buffers have no frames (never used, or decommitted when freed): they read
        // as zeros until drawn.
        let (front, back) = slot_buffers(at);
        let id = pool.next_id;
        pool.next_id = pool.next_id.wrapping_add(1).max(1);
        let order = pool.next_order;
        pool.next_order += 1;
        pool.slots[at] = Surface { id, owner, order, width: w, height: h, front, back, map_len, title, title_len, ..FREE };
        desc_of(&pool.slots[at], true)
    };
    unsafe { out.write(desc) };
    bump_work();
    0
}

/// A new size for the caller's surface: its buffers' frames go back and it reads as zeros
/// until drawn again (the buffers stay where they are); `*out` describes it. 0, or a negative
/// errno.
extern "C" fn mkp_wm_surface_resize(surface_id: u32, w: u32, h: u32, out: *mut WmSurfaceDesc) -> i32 {
    if out.is_null() || w == 0 || h == 0 || w > MAX_DIM || h > MAX_DIM {
        return -EINVAL;
    }
    let desc = {
        let mut pool = pool();
        let at = match find_owned(&pool, surface_id) {
            Ok(at) => at,
            Err(e) => return e,
        };
        let s = &mut pool.slots[at];
        decommit_buffers(s.front, s.back, s.map_len);
        s.map_len = buffer_len(w, h);
        s.width = w;
        s.height = h;
        s.fresh = false;
        // A VRAM buffer of the old size no longer fits: it shows nothing until committed again.
        s.gpu_handle = 0;
        s.gpu_va = 0;
        s.gpu_pitch = 0;
        desc_of(s, true)
    };
    unsafe { out.write(desc) };
    bump_work();
    0
}

/// Copies the dirty rectangle (all of it when `dirty_w` or `dirty_h` is 0) of the caller's back
/// buffer to its front buffer and tells the window manager. 0, or a negative errno.
extern "C" fn mkp_wm_surface_commit(surface_id: u32, dirty_x: u32, dirty_y: u32, dirty_w: u32, dirty_h: u32) -> i32 {
    {
        let mut pool = pool();
        let at = match find_owned(&pool, surface_id) {
            Ok(at) => at,
            Err(e) => return e,
        };
        let s = &mut pool.slots[at];
        let all = WmRect { x: 0, y: 0, w: s.width, h: s.height };
        let rect = if dirty_w == 0 || dirty_h == 0 { all } else { WmRect { x: dirty_x.min(MAX_DIM) as i32, y: dirty_y.min(MAX_DIM) as i32, w: dirty_w.min(MAX_DIM), h: dirty_h.min(MAX_DIM) }.intersect(all) };
        if !rect.is_empty() {
            unsafe { copy_rect(s.back, s.front, s.width, rect) };
        }
        s.gpu_handle = 0;
        s.gpu_va = 0;
        s.gpu_pitch = 0;
        s.generation += 1;
        s.fresh = true;
    }
    bump_work();
    0
}

/// Copies `src_rgbx` (`w` x `h` pixels, rows `w` apart, `src_len` pixels in all) into the
/// caller's back buffer at `(x, y)`, clipped to the surface. The checked path for code that may
/// not hold a raw pointer. 0, or a negative errno.
extern "C" fn mkp_wm_surface_blit(surface_id: u32, x: u32, y: u32, w: u32, h: u32, src_rgbx: *const u32, src_len: usize) -> i32 {
    if src_rgbx.is_null() || w > MAX_DIM || h > MAX_DIM || (w as usize * h as usize) > src_len {
        return -EINVAL;
    }
    let pool = pool();
    let at = match find_owned(&pool, surface_id) {
        Ok(at) => at,
        Err(e) => return e,
    };
    let s = &pool.slots[at];
    let rect = WmRect { x: x.min(MAX_DIM) as i32, y: y.min(MAX_DIM) as i32, w, h }.intersect(WmRect { x: 0, y: 0, w: s.width, h: s.height });
    for row in 0..rect.h as usize {
        let from = (rect.y as usize - y as usize + row) * w as usize + (rect.x as usize - x as usize);
        let to = (rect.y as usize + row) * s.width as usize + rect.x as usize;
        unsafe { std::ptr::copy_nonoverlapping(src_rgbx.add(from), (s.back as *mut u32).add(to), rect.w as usize) };
    }
    0
}

/// Gives the caller's surface back. 0, or a negative errno.
extern "C" fn mkp_wm_surface_destroy(surface_id: u32) -> i32 {
    {
        let mut pool = pool();
        let at = match find_owned(&pool, surface_id) {
            Ok(at) => at,
            Err(e) => return e,
        };
        let s = pool.slots[at];
        decommit_buffers(s.front, s.back, s.map_len);
        pool.slots[at] = FREE;
        EVENT_SEQ[at].fetch_add(1, Ordering::SeqCst);
        (pal().futex_wake)(EVENT_SEQ[at].as_ptr(), u32::MAX);
    }
    clipboard_bridge::clear_surface(surface_id);
    bump_work();
    0
}

/// The next event of the caller's surface, waiting up to `timeout_ms` for one. 1: `*out` is
/// the event; 0: none came (or the domains are stopping); a negative errno.
extern "C" fn mkp_wm_poll_event(surface_id: u32, out: *mut WmInputEvent, timeout_ms: u32) -> i32 {
    if out.is_null() {
        return -EINVAL;
    }
    let deadline = (pal().monotonic_ns)().saturating_add(u64::from(timeout_ms) * 1_000_000);
    loop {
        let (at, seq) = {
            let mut pool = pool();
            let at = match find_owned(&pool, surface_id) {
                Ok(at) => at,
                Err(e) => return e,
            };
            let s = &mut pool.slots[at];
            if s.ev_len > 0 {
                let ev = s.events[s.ev_head];
                s.ev_head = (s.ev_head + 1) % EVENT_QUEUE;
                s.ev_len -= 1;
                unsafe { out.write(ev) };
                return 1;
            }
            // Read under the lock: a dispatch counts it up under the lock after its push.
            (at, EVENT_SEQ[at].load(Ordering::SeqCst))
        };
        if stopping() || timeout_ms == 0 {
            return 0;
        }
        let Some(left) = left_ns(deadline) else { return 0 };
        (pal().futex_wait)(EVENT_SEQ[at].as_ptr(), seq, left);
    }
}

// --- the window manager's functions ------------------------------------------------------------

/// Sleeps until the work counter differs from `last_seq` (a commit, a surface made, resized or
/// gone, input queued), the domains stop, or `timeout_ms` passes. Returns the counter.
extern "C" fn mkp_wm_wait_work(last_seq: u32, timeout_ms: u32) -> u32 {
    let deadline = (pal().monotonic_ns)().saturating_add(u64::from(timeout_ms) * 1_000_000);
    loop {
        let seq = WORK_SEQ.load(Ordering::SeqCst);
        if seq != last_seq || stopping() {
            return seq;
        }
        let Some(left) = left_ns(deadline) else { return seq };
        (pal().futex_wait)(WORK_SEQ.as_ptr(), last_seq, left);
    }
}

/// The oldest event of the input queue. 1: `*out` is it; 0: the queue is empty.
extern "C" fn mkp_wm_pop_global_input(out: *mut WmInputEvent) -> i32 {
    if out.is_null() {
        return -EINVAL;
    }
    match INPUT_TO_WM.try_pop() {
        Some(ev) => {
            if (1..=4).contains(&ev.kind) {
                // Pointer, button, key and scroll: what a frame can answer.
                frame_latency().note_input(ev.timestamp_ns, (pal().monotonic_ns)());
            }
            unsafe { out.write(ev) };
            1
        }
        None => 0,
    }
}

/// Puts `*ev` in surface `surface_id`'s queue (a full queue drops its oldest) and wakes its
/// owner. 0, or a negative errno.
extern "C" fn mkp_wm_dispatch_event(surface_id: u32, ev: *const WmInputEvent) -> i32 {
    if ev.is_null() {
        return -EINVAL;
    }
    let ev = unsafe { ev.read() };
    if ev.kind == 5 {
        if ev.a != 0 {
            clipboard_bridge::set_focused_surface(Some(surface_id));
        } else if clipboard_bridge::focused_surface() == Some(surface_id) {
            clipboard_bridge::set_focused_surface(None);
        }
    }
    let at = {
        let mut pool = pool();
        let Some(at) = find(&pool, surface_id) else { return -ENOENT };
        let s = &mut pool.slots[at];
        if s.ev_len == EVENT_QUEUE {
            s.ev_head = (s.ev_head + 1) % EVENT_QUEUE;
            s.ev_len -= 1;
        }
        let tail = (s.ev_head + s.ev_len) % EVENT_QUEUE;
        s.events[tail] = ev;
        s.ev_len += 1;
        EVENT_SEQ[at].fetch_add(1, Ordering::SeqCst);
        at
    };
    (pal().futex_wake)(EVENT_SEQ[at].as_ptr(), u32::MAX);
    0
}

/// The ids of the surfaces there are, oldest first, the first `cap` of them at `out_ids`;
/// returns how many there are.
extern "C" fn mkp_wm_list_surfaces(out_ids: *mut u32, cap: usize) -> usize {
    let mut infos = [SurfaceInfo::EMPTY; MAX_SURFACES];
    let n = snapshot_surfaces(&mut infos);
    if !out_ids.is_null() {
        for (i, info) in infos[..n.min(cap)].iter().enumerate() {
            unsafe { out_ids.add(i).write(info.id) };
        }
    }
    n
}

/// Surface `surface_id`'s description (no back buffer) and title (`title_cap` bytes at most);
/// with `out_pixels` (`cap_pixels` of them), a copy of its committed pixels, rows `width`
/// apart. Returns the title's length; `-ENOSPC` (with `*out_desc` set) when `cap_pixels` is
/// short of the surface; another negative errno.
extern "C" fn mkp_wm_read_surface_front(surface_id: u32, out_desc: *mut WmSurfaceDesc, out_title: *mut u8, title_cap: usize, out_pixels: *mut u32, cap_pixels: usize) -> i32 {
    let pool = pool();
    let Some(at) = find(&pool, surface_id) else { return -ENOENT };
    let s = &pool.slots[at];
    if !out_desc.is_null() {
        unsafe { out_desc.write(desc_of(s, false)) };
    }
    if !out_title.is_null() {
        let n = s.title_len.min(title_cap);
        unsafe { std::ptr::copy_nonoverlapping(s.title.as_ptr(), out_title, n) };
    }
    if !out_pixels.is_null() && cap_pixels > 0 {
        let need = s.width as usize * s.height as usize;
        if cap_pixels < need {
            return -ENOSPC;
        }
        // Under the lock: the buffer cannot be unmapped while it is copied.
        unsafe { std::ptr::copy_nonoverlapping(s.front as *const u32, out_pixels, need) };
    }
    s.title_len as i32
}

/// The 12x18 arrow: `X` outline (black), `o` fill (white), `.` transparent. The same as
/// `os/wm/src/compositor.rs`'s `CURSOR_SPRITE`.
const CURSOR_SPRITE: [&str; 18] = [
    "X...........",
    "XX..........",
    "XoX.........",
    "XooX........",
    "XoooX.......",
    "XooooX......",
    "XoooooX.....",
    "XooooooX....",
    "XoooooooX...",
    "XooooooooX..",
    "XoooooooooX.",
    "XooooooXXXXX",
    "XoooXooX....",
    "XooXXooX....",
    "XoX..XooX...",
    "XX...XooX...",
    "X.....XooX..",
    "......XXX...",
];
const CURSOR_W: u32 = 12;
const CURSOR_H: u32 = 18;

/// Writes `rect` of the composited frame to the screen.
fn blit_to_gop(st: &Frame, rect: WmRect) {
    let base = pal().fb_va as *mut u32;
    for row in rect.y as usize..rect.y as usize + rect.h as usize {
        let src = unsafe { (st.fb as *const u32).add(row * st.width as usize + rect.x as usize) };
        let dst = unsafe { base.add(row * st.gop_stride as usize + rect.x as usize) };
        if st.rgbx {
            for i in 0..rect.w as usize {
                unsafe { dst.add(i).write_volatile(to_gop(src.add(i).read(), true)) };
            }
        } else {
            // One sequential burst into the write-combining mapping.
            unsafe { std::ptr::copy_nonoverlapping(src, dst, rect.w as usize) };
        }
    }
}

/// Draws the cursor on the screen with its hot spot at `(cx, cy)`; returns the rectangle.
fn draw_cursor_gop(st: &Frame, cx: i32, cy: i32) -> WmRect {
    let base = pal().fb_va as *mut u32;
    let (outline, fill) = (to_gop(0x0000_0000, st.rgbx), to_gop(0x00FF_FFFF, st.rgbx));
    for (row, line) in CURSOR_SPRITE.iter().enumerate() {
        let py = cy + row as i32;
        if py < 0 || py >= st.height as i32 {
            continue;
        }
        for (col, ch) in line.bytes().enumerate() {
            let px = cx + col as i32;
            if px < 0 || px >= st.width as i32 {
                continue;
            }
            let pixel = match ch {
                b'X' => outline,
                b'o' => fill,
                _ => continue,
            };
            unsafe { base.add(py as usize * st.gop_stride as usize + px as usize).write_volatile(pixel) };
        }
    }
    WmRect { x: cx, y: cy, w: CURSOR_W, h: CURSOR_H }
}

/// `px` of a dimension of `dim` as 0..=65535 over it.
fn px_to_norm(px: i32, dim: u32) -> u16 {
    if dim == 0 {
        return 0;
    }
    ((((px.clamp(0, dim as i32 - 1) as u32) * 65536 + dim / 2) / dim).min(65535)) as u16
}

/// The window manager's frame: copies the `dirty` rectangle of `pixels` (`w` x `h`, the
/// screen's size, cursor-free) into the composited frame; writes it, the old cursor's
/// rectangle and the cursor at screen pixel `(cursor_x, cursor_y)` (when visible) to the
/// screen; then counts the frame, stamps its snapshot and wakes its readers. 0, or a negative
/// errno.
#[allow(clippy::too_many_arguments)]
extern "C" fn mkp_wm_present_frame(pixels: *const u32, w: u32, h: u32, dirty: *const WmRect, cursor_x: u16, cursor_y: u16, cursor_shape: u8, cursor_visible: u8) -> i32 {
    if pixels.is_null() || dirty.is_null() {
        return -EINVAL;
    }
    let dirty = unsafe { dirty.read() };
    {
        let mut st = frame();
        if st.fb == 0 {
            return -ENODEV;
        }
        if w != st.width || h != st.height {
            return -EINVAL;
        }
        let screen = WmRect { x: 0, y: 0, w, h };
        let d = dirty.intersect(screen);
        // 1. The cursor-free frame.
        if !d.is_empty() {
            for row in d.y as usize..d.y as usize + d.h as usize {
                let at = row * w as usize + d.x as usize;
                unsafe { std::ptr::copy_nonoverlapping(pixels.add(at), (st.fb as *mut u32).add(at), d.w as usize) };
            }
        }
        show_frame(&mut st, d, i32::from(cursor_x), i32::from(cursor_y), cursor_shape, cursor_visible);
    }
    (pal().futex_wake)(FRAME_WORD.as_ptr(), u32::MAX);
    0
}

/// After the composited frame took its dirty rectangle `d`: the screen gets `d`, where the
/// cursor was and the cursor at screen pixel `(cx, cy)` (when visible), the write-combining
/// writes are fenced, and only then the frame counts (its snapshot stamped, `FRAME_WORD`
/// counted up; the caller wakes the readers once the lock is let go): whoever sees a frame
/// number sees its pixels on the screen.
fn show_frame(st: &mut Frame, d: WmRect, cx: i32, cy: i32, cursor_shape: u8, cursor_visible: u8) {
    let begin_ns = (pal().monotonic_ns)();
    let (w, h) = (st.width, st.height);
    let screen = WmRect { x: 0, y: 0, w, h };
    if st.gop_ok {
        if !d.is_empty() {
            blit_to_gop(st, d);
        }
        if let Some(old) = st.cursor_drawn {
            let old = old.intersect(screen);
            if !old.is_empty() {
                blit_to_gop(st, old);
            }
        }
        let drawn = if cursor_visible != 0 { Some(draw_cursor_gop(st, cx, cy)) } else { None };
        st.cursor_drawn = drawn;
        fence(Ordering::SeqCst);
    }
    let seq = st.snapshot.frame_seq + 1;
    let built_ns = (pal().monotonic_ns)();
    st.snapshot = WmFrameSnapshot {
        width: w,
        height: h,
        frame_seq: seq,
        built_ns,
        dirty: d,
        cursor_x: px_to_norm(cx, w),
        cursor_y: px_to_norm(cy, h),
        cursor_shape,
        cursor_visible,
        _pad: [0; 2],
    };
    // The screen is linear memory with no latch or period to read: flip and target stay 0.
    let ring = frame_latency();
    let (t_irq_ns, t_deliver_ns) = ring.take_input();
    let sample = FrameLatencySample { frame_seq: seq, t_irq_ns, t_deliver_ns, t_begin_ns: begin_ns,
        t_submit_ns: built_ns, ..Default::default() };
    #[cfg(feature = "gpu-pci")]
    if let Some(registry) = crate::GPU_REGISTRY.get() {
        registry.notify_compositor_motion(begin_ns, 0);
        registry.record_compositor_frame(ring, sample);
    } else {
        ring.record(&sample);
    }
    #[cfg(not(feature = "gpu-pci"))]
    ring.record(&sample);
    FRAME_WORD.fetch_add(1, Ordering::SeqCst);
}

/// Puts `*ev` (pointer in screen pixels; a 0 time stamp is stamped now) in the window manager's
/// input queue and wakes it. 0; `-EAGAIN` when the queue is full.
extern "C" fn mkp_input_inject(ev: *const WmInputEvent) -> i32 {
    if ev.is_null() {
        return -EINVAL;
    }
    let mut ev = unsafe { ev.read() };
    if ev.timestamp_ns == 0 {
        ev.timestamp_ns = (pal().monotonic_ns)();
    }
    match INPUT_TO_WM.try_push(ev, Some(&WORK_SEQ)) {
        Ok(()) => 0,
        Err(_) => -EAGAIN,
    }
}

/// The newest frame after `last_frame_seq`, waiting up to `timeout_ms`: its snapshot at
/// `*out_meta` and, when `cap_pixels` holds the whole screen, its cursor-free pixels. 1: a new
/// frame; 0: none came (or the domains are stopping); a negative errno.
extern "C" fn mkp_wm_wait_frame(last_frame_seq: u64, timeout_ms: u32, out_meta: *mut WmFrameSnapshot, out_pixels: *mut u32, cap_pixels: usize) -> i32 {
    let deadline = (pal().monotonic_ns)().saturating_add(u64::from(timeout_ms) * 1_000_000);
    loop {
        let word = FRAME_WORD.load(Ordering::SeqCst);
        {
            let st = frame();
            if st.fb == 0 {
                return -ENODEV;
            }
            if st.snapshot.frame_seq != last_frame_seq {
                if !out_meta.is_null() {
                    unsafe { out_meta.write(st.snapshot) };
                }
                let need = st.width as usize * st.height as usize;
                if !out_pixels.is_null() && cap_pixels != 0 && cap_pixels < need {
                    return -ENOSPC;
                }
                if !out_pixels.is_null() && cap_pixels >= need {
                    unsafe { std::ptr::copy_nonoverlapping(st.fb as *const u32, out_pixels, need) };
                }
                return 1;
            }
        }
        if stopping() {
            return 0;
        }
        let Some(left) = left_ns(deadline) else { return 0 };
        (pal().futex_wait)(FRAME_WORD.as_ptr(), word, left);
    }
}

// --- Slice 4A: the GPU compositor ----------------------------------------------------------------
//
// Locks, never nested: a commit takes the GPU bridge's (to check the buffer), lets it go, then
// the pool's; a scene takes the pool's (the surfaces' sources, CPU pixels copied out), lets it
// go, then the GPU bridge's (the graph, the readback), lets it go, then the frame's.

/// 1 when the window manager's frames are composed on the GPU (`mkp_wm_gpu_present_scene`).
extern "C" fn mkp_wm_gpu_available() -> i32 {
    i32::from(nv_bridge::compositor_active())
}

/// Shows the caller's VRAM buffer `gpu_handle` as surface `surface_id`'s pixels, rows
/// `src_pitch` bytes apart, until its next commit or resize: no pixel goes through the CPU. The
/// dirty rectangle is the whole surface. 0, or a negative errno (`-ENODEV`: no GPU compositor;
/// `-EPERM`: another domain's buffer or surface; `-EINVAL`: a pitch or a buffer that does not
/// hold the surface).
extern "C" fn mkp_wm_surface_commit_gpu(surface_id: u32, gpu_handle: u32, src_pitch: u32, _dirty_x: u32, _dirty_y: u32, _dirty_w: u32, _dirty_h: u32) -> i32 {
    let owner = caller();
    if owner == 0 {
        return -EPERM;
    }
    if gpu_handle == 0 || src_pitch == 0 || src_pitch % 4 != 0 {
        return -EINVAL;
    }
    let (va, buf_len) = match nv_bridge::gpu_buffer_of(owner, gpu_handle) {
        Ok(b) => b,
        Err(e) => return e,
    };
    {
        let mut pool = pool();
        let at = match find_owned(&pool, surface_id) {
            Ok(at) => at,
            Err(e) => return e,
        };
        let s = &mut pool.slots[at];
        let row = u64::from(s.width) * 4;
        let span = u64::from(src_pitch).checked_mul(u64::from(s.height - 1)).and_then(|o| o.checked_add(row));
        if u64::from(src_pitch) < row || span.is_none_or(|end| end > buf_len) {
            return -EINVAL;
        }
        s.gpu_handle = gpu_handle;
        s.gpu_va = va;
        s.gpu_pitch = src_pitch;
        s.generation += 1;
        s.fresh = true;
    }
    bump_work();
    0
}

/// What a scene is turned into before the GPU bridge's lock, kept for the next frame (the
/// window manager's thread only).
#[derive(Default)]
struct SceneScratch {
    ops: Vec<WmGpuOp>,
    resolved: Vec<WmComposeOp>,
    /// The chrome, then each CPU surface's committed pixels, each from a 256-byte boundary.
    atlas: Vec<u8>,
    /// Where each CPU surface of this frame went in the atlas.
    placed: Vec<(u32, u64)>,
    /// The dirty rectangle read back.
    rows: Vec<u8>,
}

thread_local! {
    static SCENE: RefCell<SceneScratch> = RefCell::new(SceneScratch::default());
}

/// Composes the window manager's scene on the GPU: `op_count` operations at `ops` in painter's
/// order with `chrome_len` chrome pixels at `chrome`, into the composited frame and onto the
/// screen (its dirty rectangle, with the cursor of `*desc`). 0, or a negative errno (the window
/// manager then composes that frame on the CPU): `-ENODEV` no compositor, `-ENOSPC` the CPU
/// surfaces and the chrome do not fit the upload atlas, `-EINVAL` a bad scene.
extern "C" fn mkp_wm_gpu_present_scene(desc: *const WmGpuFrameDesc, ops: *const WmGpuOp, op_count: usize, chrome: *const u32, chrome_len: usize) -> i32 {
    if desc.is_null() || (op_count > 0 && ops.is_null()) || (chrome_len > 0 && chrome.is_null()) || op_count > WM_GPU_MAX_OPS {
        return -EINVAL;
    }
    let (fb_w, fb_h) = {
        let st = frame();
        if st.fb == 0 {
            return -ENODEV;
        }
        (st.width, st.height)
    };
    if chrome_len > fb_w as usize * fb_h as usize {
        return -EINVAL;
    }
    // 1. The caller's memory, read before any lock: a bad pointer faults the caller alone.
    let desc = unsafe { desc.read_unaligned() };
    if (desc.width, desc.height) != (fb_w, fb_h) {
        return -EINVAL;
    }
    SCENE.with(|scene| {
        let mut guard = scene.borrow_mut();
        let sc = &mut *guard;
        sc.ops.clear();
        sc.ops.extend((0..op_count).map(|i| unsafe { ops.add(i).read_unaligned() }));
        sc.atlas.clear();
        sc.atlas.extend((0..chrome_len).flat_map(|i| unsafe { chrome.add(i).read_unaligned() }.to_le_bytes()));
        sc.atlas.resize(sc.atlas.len().next_multiple_of(256), 0);
        // 2. The surfaces' sources under the pool's lock alone.
        sc.resolved.clear();
        sc.placed.clear();
        {
            let pool = pool();
            for op in &sc.ops {
                let mut r = WmComposeOp { kind: op.kind, src: WmSrc::Empty, src_x: op.src_x, src_y: op.src_y, dst_x: op.dst_x, dst_y: op.dst_y, width: op.width, height: op.height, color: op.color & 0x00FF_FFFF, alpha: op.alpha };
                match op.kind {
                    WM_OP_FILL => {}
                    WM_OP_BLIT_CHROME => {
                        let (first, stride) = (u64::from(op.surface_id), op.src_x);
                        if stride < op.width {
                            return -EINVAL;
                        }
                        r.src = WmSrc::Atlas { offset: first * 4, pitch: stride.saturating_mul(4) };
                        r.src_x = 0;
                        r.src_y = 0;
                    }
                    WM_OP_BLIT_SURFACE => {
                        let at = find(&pool, op.surface_id);
                        let s = at.map(|at| &pool.slots[at]).filter(|s| op.src_x.checked_add(op.width).is_some_and(|r| r <= s.width) && op.src_y.checked_add(op.height).is_some_and(|b| b <= s.height));
                        if let Some(s) = s {
                            if s.gpu_handle != 0 {
                                r.src = WmSrc::Vram { owner: s.owner, handle: s.gpu_handle, va: s.gpu_va, pitch: s.gpu_pitch };
                            } else {
                                let offset = match sc.placed.iter().find(|p| p.0 == s.id) {
                                    Some(p) => p.1,
                                    None => {
                                        let offset = sc.atlas.len();
                                        let bytes = s.width as usize * s.height as usize * 4;
                                        if offset + bytes > nv_bridge::PRESENT_STRIP_BYTES {
                                            return -ENOSPC;
                                        }
                                        // Under the lock: the buffer cannot be unmapped while it is copied.
                                        sc.atlas.extend_from_slice(unsafe { std::slice::from_raw_parts(s.front as *const u8, bytes) });
                                        sc.atlas.resize(sc.atlas.len().next_multiple_of(256), 0);
                                        sc.placed.push((s.id, offset as u64));
                                        offset as u64
                                    }
                                };
                                r.src = WmSrc::Atlas { offset, pitch: s.width * 4 };
                            }
                        }
                    }
                    _ => return -EINVAL,
                }
                sc.resolved.push(r);
            }
        }
        // 3. The GPU under its bridge's lock alone.
        let screen = WmRect { x: 0, y: 0, w: fb_w, h: fb_h };
        let d = desc.dirty.intersect(screen);
        if let Err(errno) = nv_bridge::wm_compose(&sc.resolved, &sc.atlas, [d.x as u32, d.y as u32, d.w, d.h], &mut sc.rows) {
            return errno;
        }
        // 4. The frame and the screen under the frame's lock alone.
        commit_gpu_frame_to_fb_and_gop(&sc.rows, d, desc.cursor_x, desc.cursor_y, desc.cursor_shape, desc.cursor_visible)
    })
}

/// The GPU-composed dirty rectangle `d` (`rows`, `d.w * 4` bytes apart) into the composited
/// frame, then the screen, the cursor and the frame's count as `mkp_wm_present_frame` does them.
pub(crate) fn commit_gpu_frame_to_fb_and_gop(rows: &[u8], d: WmRect, cursor_x: u16, cursor_y: u16, cursor_shape: u8, cursor_visible: u8) -> i32 {
    let row = d.w as usize * 4;
    if rows.len() < row * d.h as usize {
        return -EINVAL;
    }
    {
        let mut st = frame();
        if st.fb == 0 {
            return -ENODEV;
        }
        let d = d.intersect(WmRect { x: 0, y: 0, w: st.width, h: st.height });
        for r in 0..d.h as usize {
            let at = (d.y as usize + r) * st.width as usize + d.x as usize;
            unsafe { std::ptr::copy_nonoverlapping(rows[r * row..].as_ptr(), (st.fb as *mut u32).add(at) as *mut u8, d.w as usize * 4) };
        }
        show_frame(&mut st, d, i32::from(cursor_x), i32::from(cursor_y), cursor_shape, cursor_visible);
    }
    (pal().futex_wake)(FRAME_WORD.as_ptr(), u32::MAX);
    0
}

/// The GPU compositor's counts at `*out`. 0, or a negative errno (`-ENODEV`: none).
extern "C" fn mkp_wm_gpu_stats(out: *mut WmGpuStats) -> i32 {
    if out.is_null() {
        return -EINVAL;
    }
    let Some(c) = nv_bridge::wm_gpu_counts() else { return -ENODEV };
    let stats = WmGpuStats {
        frames_composed: c.frames_composed,
        graph_replays: c.graph_replays,
        graph_rebuilds: c.graph_rebuilds,
        doorbells: c.doorbells,
        gpu_surface_blits: c.gpu_surface_blits,
        blend_dispatches: c.blend_dispatches,
        fill_dispatches: c.fill_dispatches,
        vram_live_allocs: c.vram_live_allocs,
    };
    unsafe { out.write_unaligned(stats) };
    0
}

extern "C" fn mkp_wm_take_event_bytes(surface_id: u32, payload_id: u32, dst: *mut u8, cap: usize) -> i64 {
    if cap > 0 && dst.is_null() { return -i64::from(EINVAL); }
    if let Err(e) = find_owned(&pool(), surface_id) { return i64::from(e); }
    let out = if cap == 0 { &mut [][..] } else { unsafe { std::slice::from_raw_parts_mut(dst, cap) } };
    clipboard_bridge::take_event_bytes(surface_id, payload_id, out)
}

extern "C" fn mkp_wm_clipboard_set(slot: u32, data: *const u8, len: usize) -> i32 {
    let _kept = relax_compiler::zone_alloc::kept();
    if len > 0 && data.is_null() { return -EINVAL; }
    let slice = if len == 0 { &[] } else { unsafe { std::slice::from_raw_parts(data, len) } };
    let rc = clipboard_bridge::clipboard_set(slot, slice);
    if rc == 0 {
        crate::vm_bridge::host_clipboard_changed(slot, slice);
    }
    rc
}

extern "C" fn mkp_wm_clipboard_read(slot: u32, surface_id: u32, dst: *mut u8, cap: usize) -> i64 {
    if cap > 0 && dst.is_null() { return -i64::from(EINVAL); }
    if let Err(e) = find_owned(&pool(), surface_id) { return i64::from(e); }
    let out = if cap == 0 { &mut [][..] } else { unsafe { std::slice::from_raw_parts_mut(dst, cap) } };
    clipboard_bridge::clipboard_read(slot, surface_id, false, out)
}

extern "C" fn mkp_wm_set_keyboard_layout(layout_id: u32) -> i32 {
    clipboard_bridge::set_keyboard_layout(layout_id)
}

/// The OS "Switch OS" restarts into: UEFI default on x86-64, macOS startup disk on Apple Silicon,
/// or stock firmware on Rigol DHO800/DHO900 scopes.
extern "C" fn mkp_wm_return_os() -> u32 {
    select_return_os(
        pal().version,
        PAL_REBOOT_VERSION,
        cfg!(target_arch = "x86_64"),
        crate::app_boot::is_apple_silicon_host(),
    )
    .0
}

/// Restarts into the OS `mkp_wm_return_os` names. `confirm` must be `WM_SWITCH_OS_MAGIC`; it
/// returns only when the machine did not restart (a negative errno), as when a file could not be
/// written back.
extern "C" fn mkp_wm_switch_os(confirm: u64) -> i32 {
    if confirm != WM_SWITCH_OS_MAGIC {
        return -EINVAL;
    }
    if pal().version < PAL_REBOOT_VERSION {
        return -ENOSYS;
    }
    let (_, mode) = select_return_os(
        pal().version,
        PAL_REBOOT_VERSION,
        cfg!(target_arch = "x86_64"),
        crate::app_boot::is_apple_silicon_host(),
    );
    let rc = match crate::fs_bridge::flush_before_restart() {
        Ok(()) => (pal().reboot_mode)(mode),
        Err(e) => -e,
    };
    bump_work(); // the window manager shows the failure now, not at its next wait's end
    rc
}

/// The screen shows the composited frame everywhere outside the cursor; else the first pixel
/// that differs (`x, y`, the frame's, the screen's).
pub fn screen_matches_frame() -> Result<u64, (u32, u32, u32, u32)> {
    let st = frame();
    if st.fb == 0 || !st.gop_ok {
        return Ok(0);
    }
    // This exhaustive read is a direct VM gate. Physical scanout needs a DMA
    // snapshot and must never be treated as ordinary host RAM.
    if pal().boot_flags & makepad_os_core::abi::BOOT_FLAG_KVM == 0 {
        eprintln!("[wm] full screen parity requires a RAM framebuffer");
        return Err((0, 0, 0, 0));
    }
    let cursor = st.cursor_drawn.unwrap_or_default();
    let mut compared = 0;
    for y in 0..st.height {
        for x in 0..st.width {
            if cursor.intersect(WmRect { x: x as i32, y: y as i32, w: 1, h: 1 }).w != 0 {
                continue;
            }
            let ours = unsafe { (st.fb as *const u32).add(y as usize * st.width as usize + x as usize).read() } & 0x00FF_FFFF;
            // SAFETY: the validated VM framebuffer is guest RAM under the frame lock.
            let raw = unsafe { (pal().fb_va as *const u32).add(y as usize * st.gop_stride as usize + x as usize).read() };
            let theirs = from_gop(raw, st.rgbx);
            if ours != theirs {
                return Err((x, y, ours, theirs));
            }
            compared += 1;
        }
    }
    Ok(compared)
}
