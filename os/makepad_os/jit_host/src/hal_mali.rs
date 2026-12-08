//! Hardware ARM Mali-T860 MP4 (Midgard v5) backend for `makepad-hal` on MakepadOS.
//!
//! Drives the physical Mali-T860 MP4 GPU on the Rigol DHO924S (Rockchip RK3399) directly via
//! `makepad_os_mali::MaliDevice` (`VERTEX -> TILER -> FRAGMENT` Midgard job chains, 4-level LPAE
//! MMU, linear MFBD scanout writeback to `pal.fb.phys_base`) and `makepad_os_mali_midgard`
//! (`MKPMAL1` compiled Midgard VLIW draw shaders).
//!
//! Zero software rasterizer: every pass and draw call executes on Mali-T860 hardware (or
//! `makepad_os_mali::mock::MockMaliHw` in host unit tests).

use dho900_input::{
    frontpanel::KEY_POWER,
    ft5422::{
        ABS_MT_POSITION_X, ABS_MT_POSITION_Y, ABS_MT_SLOT, ABS_MT_TRACKING_ID, ABS_X, ABS_Y,
        BTN_TOUCH, MAX_POINTS, SYN_REPORT,
    },
};
use makepad_hal::buffers::{self, CmdView, PipelineBlob, Wire};
use makepad_hal::exec::{self, Gpu, LentState, PipeStatus, SubmittedFrame};
use makepad_hal::lease::Lease;
use makepad_hal::ledger::Kind;
use makepad_hal::session::{BufferObj, LentRef, Session, TextureObj, World};
use makepad_hal::types::*;
use makepad_hal::{Backend, BackendCtx, FastMap, Hal, Pixels};
use makepad_os_core::abi::{
    KernelPalTable, PixelFormat, VirtioInputEvent, DMA_FLAG_BELOW_4G, DMA_FLAG_CACHE_WC, EV_ABS,
    EV_KEY, EV_SYN, VA_MMIO_BASE,
};
use makepad_os_core::drv::{Clock, Mmio};
use makepad_os_mali::desc::{
    swizzle, AttributeBuffer, AttributeMeta, BlendMode, ColorTargetFormat, DrawMode, IndexType,
    MaliFormat, Sampler, Texture2d, Viewport, UBO_ALIGN,
};
use makepad_os_mali::draw::{MaliDrawCall, MaliStageCode};
use makepad_os_mali::jm::MaliDevice;
use makepad_os_mali::mmu::{MapFlags, MAX_GPU_VA, PAGE_SIZE};
use makepad_os_mali::{GpuAlloc, GpuBuf, GPU_BASE};
use makepad_os_mali_midgard::binary::{block, BankCopy, MaliDrawBinary};
use std::sync::atomic::{AtomicU64, Ordering};

/// Required alignment for HAL uniform stream slices (every 256-byte aligned slice is also 16-byte aligned).
const UNIFORM_ALIGN: u32 = 16;

/// Target display pacing interval (~60 Hz for the 1024x600 VOPL/MIPI-DSI panel).
const DISPLAY_PERIOD_NS: u64 = 16_666_667;

/// Initial size of the reusable GPU uniform arena for per-frame `cbuf0` banks.
const CBUF_ARENA_INIT: usize = 64 * 1024;

// Verify HAL uniform slot ordering matches `MaliDrawBinary::block`.
const _: () = assert!(block::PASS == 0);
const _: () = assert!(block::DRAW_CALL == 1 + uniform_slot::DRAW_CALL as u16);
const _: () = assert!(block::DRAW_LIST == 1 + uniform_slot::DRAW_LIST as u16);
const _: () = assert!(block::DYN == 1 + uniform_slot::DYN as u16);
const _: () = assert!(block::SCOPE == 1 + uniform_slot::SCOPE as u16);

static FRAMES_SUBMITTED: AtomicU64 = AtomicU64::new(0);
static DRAWS_SUBMITTED: AtomicU64 = AtomicU64::new(0);
static SUBMIT_ERRORS: AtomicU64 = AtomicU64::new(0);

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct MaliStats {
    pub frames: u64,
    pub draws: u64,
    pub errors: u64,
}

pub fn stats() -> MaliStats {
    MaliStats {
        frames: FRAMES_SUBMITTED.load(Ordering::Relaxed),
        draws: DRAWS_SUBMITTED.load(Ordering::Relaxed),
        errors: SUBMIT_ERRORS.load(Ordering::Relaxed),
    }
}

#[inline]
fn dma_barrier() {
    #[cfg(target_arch = "aarch64")]
    // SAFETY: architectural data synchronization barrier ensuring Normal-NC DMA writes/reads complete.
    unsafe {
        core::arch::asm!("dsb sy", options(nostack, preserves_flags));
    }
    #[cfg(not(target_arch = "aarch64"))]
    core::sync::atomic::fence(Ordering::SeqCst);
}

/// Volatile MMIO window over MakepadOS's kernel-mapped SoC/PCIe device space (`VA_MMIO_BASE + pa`).
#[derive(Clone, Copy)]
pub struct PalMmio {
    base_va: u64,
}

impl PalMmio {
    pub const fn from_pa(pa: u64) -> Self {
        Self { base_va: VA_MMIO_BASE + pa }
    }

    #[allow(dead_code)]
    pub const fn from_va(base_va: u64) -> Self {
        Self { base_va }
    }
}

impl Mmio for PalMmio {
    fn r8(&self, off: u32) -> u8 {
        // SAFETY: `base_va + off` is inside the kernel's Device-nGnRnE MMIO mapping.
        unsafe { ((self.base_va + u64::from(off)) as *const u8).read_volatile() }
    }
    fn r16(&self, off: u32) -> u16 {
        // SAFETY: `base_va + off` is inside the kernel's Device-nGnRnE MMIO mapping.
        unsafe { ((self.base_va + u64::from(off)) as *const u16).read_volatile() }
    }
    fn r32(&self, off: u32) -> u32 {
        // SAFETY: `base_va + off` is inside the kernel's Device-nGnRnE MMIO mapping.
        unsafe { ((self.base_va + u64::from(off)) as *const u32).read_volatile() }
    }
    fn w8(&self, off: u32, v: u8) {
        // SAFETY: `base_va + off` is inside the kernel's Device-nGnRnE MMIO mapping.
        unsafe { ((self.base_va + u64::from(off)) as *mut u8).write_volatile(v) }
    }
    fn w16(&self, off: u32, v: u16) {
        // SAFETY: `base_va + off` is inside the kernel's Device-nGnRnE MMIO mapping.
        unsafe { ((self.base_va + u64::from(off)) as *mut u16).write_volatile(v) }
    }
    fn w32(&self, off: u32, v: u32) {
        // SAFETY: `base_va + off` is inside the kernel's Device-nGnRnE MMIO mapping.
        unsafe { ((self.base_va + u64::from(off)) as *mut u32).write_volatile(v) }
    }
}

/// Monotonic clock adapter backed by `KernelPalTable`.
#[derive(Clone, Copy)]
pub struct PalClock {
    pal: &'static KernelPalTable,
}

impl PalClock {
    pub const fn new(pal: &'static KernelPalTable) -> Self {
        Self { pal }
    }
}

impl Clock for PalClock {
    fn now_ns(&self) -> u64 {
        (self.pal.monotonic_ns)()
    }

    fn wait(&self, ns: u64) {
        let start = (self.pal.monotonic_ns)();
        while (self.pal.monotonic_ns)().wrapping_sub(start) < ns {
            if ns >= 50_000 {
                (self.pal.thread_yield)();
            } else {
                core::hint::spin_loop();
            }
        }
    }
}

/// Contiguous non-cacheable/WC DMA allocator backed by `KernelPalTable::dma_alloc` / `dma_free`.
pub struct PalGpuAlloc {
    pal: &'static KernelPalTable,
}

impl PalGpuAlloc {
    pub const fn new(pal: &'static KernelPalTable) -> Self {
        Self { pal }
    }
}

impl GpuAlloc for PalGpuAlloc {
    fn alloc_gpu(&mut self, size: usize, align: usize) -> Option<GpuBuf> {
        let align = align.max(PAGE_SIZE);
        let bytes = size.max(PAGE_SIZE).next_multiple_of(align);
        let mut va = 0u64;
        let mut pa = 0u64;
        let rc = (self.pal.dma_alloc)(bytes, DMA_FLAG_CACHE_WC | DMA_FLAG_BELOW_4G, &mut va, &mut pa);
        if rc != 0 || va == 0 || pa == 0 {
            return None;
        }
        dma_barrier();
        Some(GpuBuf { va, pa, len: bytes })
    }

    fn free_gpu(&mut self, buf: GpuBuf) {
        if buf.va != 0 {
            let _ = (self.pal.dma_free)(buf.va);
        }
    }

    fn read_buf(&self, buf: &GpuBuf, offset: usize, dst: &mut [u8]) {
        assert!(offset.checked_add(dst.len()).is_some_and(|end| end <= buf.len));
        if dst.is_empty() {
            return;
        }
        dma_barrier();
        // SAFETY: `buf.va` is a valid kernel DMA mapping of `buf.len` bytes; bounds checked above.
        unsafe {
            core::ptr::copy_nonoverlapping(
                (buf.va + offset as u64) as *const u8,
                dst.as_mut_ptr(),
                dst.len(),
            );
        }
    }

    fn write_buf(&mut self, buf: &GpuBuf, offset: usize, src: &[u8]) {
        assert!(offset.checked_add(src.len()).is_some_and(|end| end <= buf.len));
        if src.is_empty() {
            return;
        }
        // SAFETY: `buf.va` is a valid kernel DMA mapping of `buf.len` bytes; bounds checked above.
        unsafe {
            core::ptr::copy_nonoverlapping(
                src.as_ptr(),
                (buf.va + offset as u64) as *mut u8,
                src.len(),
            );
        }
        dma_barrier();
    }
}

/// Non-blocking input event poller seam (live `pal.input_poll_events` or no-op in host tests).
pub trait InputPoller: Send {
    fn poll_events(&mut self, out: &mut [VirtioInputEvent]) -> usize;
}

pub struct PalInput {
    pal: &'static KernelPalTable,
}

impl PalInput {
    pub const fn new(pal: &'static KernelPalTable) -> Self {
        Self { pal }
    }
}

impl InputPoller for PalInput {
    fn poll_events(&mut self, out: &mut [VirtioInputEvent]) -> usize {
        if out.is_empty() {
            return 0;
        }
        let n = (self.pal.input_poll_events)(out.as_mut_ptr(), out.len(), 0);
        if n > 0 { n as usize } else { 0 }
    }
}

#[allow(dead_code)]
pub struct NoInput;

impl InputPoller for NoInput {
    fn poll_events(&mut self, _out: &mut [VirtioInputEvent]) -> usize {
        0
    }
}

/// Scanout framebuffer descriptor owned or borrowed by `MaliBackend`.
#[derive(Clone, Copy, Debug)]
pub struct FbTarget {
    pub buf: GpuBuf,
    pub width: u32,
    pub height: u32,
    pub stride_bytes: u32,
    pub format: ColorTargetFormat,
    /// True if allocated from `GpuAlloc` (freed on drop); false for the kernel's `pal.fb`.
    pub owned: bool,
}

struct MaliTex {
    w: u32,
    h: u32,
    format: u32,
    mali_format: MaliFormat,
    swizzle: u16,
    bpp: u32,
    stride: u32,
    buf: GpuBuf,
}

struct MaliBuf {
    size: u64,
    buf: Option<GpuBuf>,
    cpu: Option<Vec<u8>>,
}

struct MaliPipe {
    bin: MaliDrawBinary,
    copies: Vec<BankCopy>,
    vs_buf: GpuBuf,
    fs_buf: GpuBuf,
    vs_stage: MaliStageCode,
    fs_stage: MaliStageCode,
    vary_meta: Vec<AttributeMeta>,
    varying_stride: u32,
    blend_flags: u32,
    samplers: Vec<Sampler>,
}

/// Prepared per-draw owned descriptor arrays borrowed by `MaliDrawCall<'_>` during `submit_frame`.
struct PreparedDraw {
    vs_stage: MaliStageCode,
    fs_stage: MaliStageCode,
    vertex_count: u32,
    instance_count: u32,
    draw_start: u32,
    index_buf: Option<(u64, IndexType, u32)>,
    attrs: Vec<AttributeBuffer>,
    attr_meta: Vec<AttributeMeta>,
    vary_meta: Vec<AttributeMeta>,
    varying_stride: u32,
    /// `(offset_in_cbuf_arena, aligned_len, bind_ubo0)` resolved against final `cbuf_arena.pa`.
    cbuf_slice: Option<(usize, usize, bool)>,
    textures: Vec<Texture2d>,
    samplers: Vec<Sampler>,
    blend: BlendMode,
    viewport: Option<Viewport>,
}

/// Multi-touch protocol B + single-touch pointer tracker for FT5422 `VirtioInputEvent`s.
#[derive(Clone, Copy, Debug)]
struct MtSlot {
    tracking_id: i32,
    x: f32,
    y: f32,
    changed: bool,
    was_active: bool,
}

impl Default for MtSlot {
    fn default() -> Self {
        Self { tracking_id: -1, x: 0.0, y: 0.0, changed: false, was_active: false }
    }
}

struct InputState {
    cur_slot: usize,
    slots: [MtSlot; MAX_POINTS],
    touch_dirty: bool,
    abs_x: f64,
    abs_y: f64,
    btn_touch: bool,
    prev_btn_touch: bool,
    pointer_dirty: bool,
}

impl Default for InputState {
    fn default() -> Self {
        Self {
            cur_slot: 0,
            slots: [MtSlot::default(); MAX_POINTS],
            touch_dirty: false,
            abs_x: 0.0,
            abs_y: 0.0,
            btn_touch: false,
            prev_btn_touch: false,
            pointer_dirty: false,
        }
    }
}

/// Real hardware ARM Mali-T860 MP4 `makepad_hal::Backend` + `exec::Gpu`.
pub struct MaliBackend<M: Mmio + Send, A: GpuAlloc + Send, C: Clock + Send, I: InputPoller> {
    dev: MaliDevice<M, A>,
    clock: C,
    input: I,
    fb: FbTarget,
    dummy_tex: MaliTex,
    cbuf_arena: GpuBuf,
    mmu_dirty: bool,
    textures: FastMap<(u32, Id), MaliTex>,
    buffers: FastMap<(u32, Id), MaliBuf>,
    pipelines: FastMap<(u32, Id), MaliPipe>,
    input_state: InputState,
    next_display_tick: u64,
    active_session: Option<u32>,
}

pub type LiveMaliBackend = MaliBackend<PalMmio, PalGpuAlloc, PalClock, PalInput>;

impl LiveMaliBackend {
    /// Initialize Mali-T860 MP4 hardware from `KernelPalTable` (soft reset, power on L2/Tiler/4
    /// shader cores, activate AS0 4-level LPAE MMU, identity-map the 1024x600 scanout framebuffer).
    pub fn open_live(pal: &'static KernelPalTable) -> Result<Self, String> {
        let mmio = PalMmio::from_pa(GPU_BASE);
        let clock = PalClock::new(pal);
        let alloc = PalGpuAlloc::new(pal);
        let mut dev = MaliDevice::init(mmio, &clock, alloc)
            .map_err(|e| format!("Mali-T860 hardware init failed: {e:?}"))?;

        let fb = if pal.fb.present != 0 && pal.fb.phys_base != 0 && pal.fb_va != 0 {
            let width = pal.fb.width.max(1);
            let height = pal.fb.height.max(1);
            let stride_bytes = pal.fb.stride_pixels.max(width) * 4;
            let len = (stride_bytes as usize) * (height as usize);
            let format = match PixelFormat::from_u32(pal.fb.format) {
                PixelFormat::Rgbx8888 => ColorTargetFormat::Rgba8888Linear,
                _ => ColorTargetFormat::Bgra8888Linear,
            };
            FbTarget {
                buf: GpuBuf { va: pal.fb_va, pa: pal.fb.phys_base, len },
                width,
                height,
                stride_bytes,
                format,
                owned: false,
            }
        } else {
            let (width, height) = (1024u32, 600u32);
            let stride_bytes = width * 4;
            let buf = dev
                .alloc
                .alloc_gpu((stride_bytes * height) as usize, PAGE_SIZE)
                .ok_or("failed to allocate fallback Mali framebuffer")?;
            FbTarget {
                buf,
                width,
                height,
                stride_bytes,
                format: ColorTargetFormat::Bgra8888Linear,
                owned: true,
            }
        };

        Self::from_device(dev, clock, PalInput::new(pal), fb)
    }

    /// Register `MaliBackend` under `backend_id::MALI` on `hal`.
    pub fn register(hal: &Hal, pal: &'static KernelPalTable) {
        hal.register_backend(
            backend_id::MALI,
            Box::new(move |_ctx: &BackendCtx| {
                let backend = LiveMaliBackend::open_live(pal)?;
                Ok(Box::new(backend) as Box<dyn Backend>)
            }),
        );
    }
}

impl<M: Mmio + Send, A: GpuAlloc + Send, C: Clock + Send, I: InputPoller> MaliBackend<M, A, C, I> {
    /// Construct a `MaliBackend` around an already-initialized `MaliDevice` and target framebuffer.
    pub fn from_device(
        mut dev: MaliDevice<M, A>,
        clock: C,
        input: I,
        fb: FbTarget,
    ) -> Result<Self, String> {
        // Identity-map the scanout framebuffer once in AS0.
        dev.mmu
            .map_range_identity(&mut dev.alloc, fb.buf.pa, fb.buf.len, MapFlags::DMA_RW)
            .map_err(|e| format!("Mali MMU map framebuffer failed: {e:?}"))?;

        // Allocate a 1x1 transparent zero dummy texture for unbound slots.
        let dummy_buf = dev
            .alloc
            .alloc_gpu(PAGE_SIZE, PAGE_SIZE)
            .ok_or("Mali dummy texture OOM")?;
        dev.mmu
            .map_buf_identity(&mut dev.alloc, &dummy_buf, MapFlags::DMA_RO)
            .map_err(|e| format!("Mali MMU map dummy texture failed: {e:?}"))?;
        let dummy_tex = MaliTex {
            w: 1,
            h: 1,
            format: format::RGBA8,
            mali_format: MaliFormat::Rgba8Unorm,
            swizzle: swizzle::RGBA,
            bpp: 4,
            stride: 16,
            buf: dummy_buf,
        };

        // Allocate reusable per-frame uniform buffer arena (256-byte aligned UBO/push banks).
        let cbuf_arena = dev
            .alloc
            .alloc_gpu(CBUF_ARENA_INIT, PAGE_SIZE)
            .ok_or("Mali uniform arena OOM")?;
        dev.mmu
            .map_buf_identity(&mut dev.alloc, &cbuf_arena, MapFlags::DMA_RO)
            .map_err(|e| format!("Mali MMU map uniform arena failed: {e:?}"))?;

        dev.mmu
            .flush_as(&dev.mmio, &clock, dev.as_nr, 0, MAX_GPU_VA, false)
            .map_err(|e| format!("Mali AS0 flush failed: {e:?}"))?;

        Ok(Self {
            dev,
            clock,
            input,
            fb,
            dummy_tex,
            cbuf_arena,
            mmu_dirty: false,
            textures: FastMap::default(),
            buffers: FastMap::default(),
            pipelines: FastMap::default(),
            input_state: InputState::default(),
            next_display_tick: 0,
            active_session: None,
        })
    }

    fn flush_mmu_if_dirty(&mut self) {
        if self.mmu_dirty {
            let _ = self
                .dev
                .mmu
                .flush_as(&self.dev.mmio, &self.clock, self.dev.as_nr, 0, MAX_GPU_VA, false);
            self.mmu_dirty = false;
        }
    }

    fn ensure_cbuf_capacity(&mut self, required: usize) -> Result<(), String> {
        if required <= self.cbuf_arena.len {
            return Ok(());
        }
        let new_len = required.next_power_of_two().max(PAGE_SIZE);
        let new_buf = self
            .dev
            .alloc
            .alloc_gpu(new_len, PAGE_SIZE)
            .ok_or("Mali uniform arena resize OOM")?;
        self.dev
            .mmu
            .map_buf_identity(&mut self.dev.alloc, &new_buf, MapFlags::DMA_RO)
            .map_err(|e| format!("Mali uniform arena map failed: {e:?}"))?;
        // Preserve already-written draws in the current pass.
        if self.cbuf_arena.len > 0 {
            let mut prev = vec![0u8; self.cbuf_arena.len];
            self.dev.alloc.read_buf(&self.cbuf_arena, 0, &mut prev);
            self.dev.alloc.write_buf(&new_buf, 0, &prev);
        }
        let old = core::mem::replace(&mut self.cbuf_arena, new_buf);
        self.dev.alloc.free_gpu(old);
        self.mmu_dirty = true;
        Ok(())
    }

    fn read_fb_rgba(&self) -> Pixels {
        let w = self.fb.width;
        let h = self.fb.height;
        let stride = self.fb.stride_bytes as usize;
        let mut raw = vec![0u8; stride * (h as usize)];
        self.dev.alloc.read_buf(&self.fb.buf, 0, &mut raw);
        let mut rgba = vec![0u8; (w as usize) * (h as usize) * 4];
        for y in 0..h as usize {
            let src_row = &raw[y * stride..y * stride + (w as usize) * 4];
            let dst_row = &mut rgba[y * (w as usize) * 4..(y + 1) * (w as usize) * 4];
            match self.fb.format {
                ColorTargetFormat::Rgba8888Linear => dst_row.copy_from_slice(src_row),
                ColorTargetFormat::Bgra8888Linear => {
                    for (s, d) in src_row.chunks_exact(4).zip(dst_row.chunks_exact_mut(4)) {
                        d[0] = s[2];
                        d[1] = s[1];
                        d[2] = s[0];
                        d[3] = s[3];
                    }
                }
                ColorTargetFormat::Xrgb8888Linear => {
                    for (s, d) in src_row.chunks_exact(4).zip(dst_row.chunks_exact_mut(4)) {
                        d[0] = s[2];
                        d[1] = s[1];
                        d[2] = s[0];
                        d[3] = 255;
                    }
                }
            }
        }
        Pixels { w, h, rgba }
    }

    fn drain_input(&mut self, world: &mut World, sid: u32) {
        let mut evs = [VirtioInputEvent::default(); 64];
        let count = self.input.poll_events(&mut evs);
        if count == 0 {
            return;
        }
        let target_sid = self.active_session.unwrap_or(sid);
        let Some(s) = world.session_mut(target_sid) else { return };
        let Some(win) = s
            .windows
            .keys_of(target_sid)
            .into_iter()
            .find(|&id| {
                s.windows
                    .get(target_sid, id)
                    .is_ok_and(|w| w.val.kind & 0xff != window_kind::BADGE)
            })
        else {
            return;
        };

        let now = self.clock.now_ns();
        s.events.set_time(now);

        for ev in &evs[..count] {
            match ev.event_type {
                EV_ABS => match ev.code {
                    ABS_MT_SLOT => {
                        self.input_state.cur_slot = (ev.value.max(0) as usize).min(MAX_POINTS - 1);
                    }
                    ABS_MT_TRACKING_ID => {
                        let slot = &mut self.input_state.slots[self.input_state.cur_slot];
                        slot.tracking_id = ev.value;
                        slot.changed = true;
                        self.input_state.touch_dirty = true;
                    }
                    ABS_MT_POSITION_X => {
                        let slot = &mut self.input_state.slots[self.input_state.cur_slot];
                        slot.x = ev.value as f32;
                        slot.changed = true;
                        self.input_state.touch_dirty = true;
                    }
                    ABS_MT_POSITION_Y => {
                        let slot = &mut self.input_state.slots[self.input_state.cur_slot];
                        slot.y = ev.value as f32;
                        slot.changed = true;
                        self.input_state.touch_dirty = true;
                    }
                    ABS_X => {
                        self.input_state.abs_x = f64::from(ev.value);
                        self.input_state.pointer_dirty = true;
                    }
                    ABS_Y => {
                        self.input_state.abs_y = f64::from(ev.value);
                        self.input_state.pointer_dirty = true;
                    }
                    _ => {}
                },
                EV_KEY => {
                    if ev.code == BTN_TOUCH {
                        self.input_state.btn_touch = ev.value != 0;
                        self.input_state.pointer_dirty = true;
                    } else {
                        let key_code = map_panel_evdev_key(ev.code);
                        if ev.value != 0 {
                            s.events.key_down(win, key_code, false, 0);
                        } else {
                            s.events.key_up(win, key_code, 0);
                        }
                    }
                }
                EV_SYN if ev.code == SYN_REPORT => {
                    if self.input_state.touch_dirty {
                        let mut pts: Vec<TouchPoint> = Vec::with_capacity(MAX_POINTS);
                        for (idx, slot) in self.input_state.slots.iter_mut().enumerate() {
                            let active = slot.tracking_id >= 0;
                            if active || slot.was_active {
                                let phase = match (slot.was_active, active, slot.changed) {
                                    (false, true, _) => input::touch::START,
                                    (true, false, _) => input::touch::STOP,
                                    (true, true, true) => input::touch::MOVE,
                                    (true, true, false) => input::touch::STABLE,
                                    (false, false, _) => continue,
                                };
                                pts.push(TouchPoint {
                                    id: idx as u32,
                                    phase,
                                    x: slot.x,
                                    y: slot.y,
                                    force: if active { 1.0 } else { 0.0 },
                                });
                            }
                            slot.was_active = active;
                            slot.changed = false;
                        }
                        if !pts.is_empty() {
                            let mut bytes = Vec::with_capacity(pts.len() * TouchPoint::SIZE);
                            for pt in &pts {
                                pt.write(&mut bytes);
                            }
                            s.events.touch(win, pts.len() as u32, &bytes);
                        }
                        self.input_state.touch_dirty = false;
                    }
                    if self.input_state.pointer_dirty {
                        let x = self.input_state.abs_x;
                        let y = self.input_state.abs_y;
                        let down = self.input_state.btn_touch;
                        let was_down = self.input_state.prev_btn_touch;
                        match (was_down, down) {
                            (false, true) => {
                                s.events.mouse_move(win, x, y, 0.0, 0.0, 0);
                                s.events.mouse_down(win, x, y, 1, 0);
                            }
                            (true, true) => {
                                s.events.mouse_move(win, x, y, 0.0, 0.0, 0);
                            }
                            (true, false) => {
                                s.events.mouse_up(win, x, y, 1, 0);
                            }
                            (false, false) => {}
                        }
                        self.input_state.prev_btn_touch = down;
                        self.input_state.pointer_dirty = false;
                    }
                }
                _ => {}
            }
        }
    }
}

fn map_panel_evdev_key(code: u16) -> u32 {
    if code == KEY_POWER {
        // KeyCode::Escape index or raw code fallback; apps can also read raw MCU frames directly.
        return 0;
    }
    u32::from(code)
}

fn map_hal_format(fmt: u32) -> Option<(MaliFormat, u16, u32)> {
    match fmt {
        format::RGBA8 => Some((MaliFormat::Rgba8Unorm, swizzle::RGBA, 4)),
        format::BGRA8 => Some((MaliFormat::Rgba8Unorm, swizzle::BGRA, 4)),
        format::R8 => Some((MaliFormat::R8Unorm, swizzle::R001, 1)),
        format::RG8 => Some((MaliFormat::Rg8Unorm, swizzle::RG01, 2)),
        format::RGBA32F => Some((MaliFormat::Rgba32F, swizzle::RGBA, 16)),
        format::DEPTH32F | format::R32F => Some((MaliFormat::R32F, swizzle::R001, 4)),
        format::R32UINT => Some((MaliFormat::R32Uint, swizzle::R001, 4)),
        _ => None,
    }
}

fn swizzle_for_lanes(lanes: u8) -> u16 {
    match lanes {
        1 => swizzle::R001,
        2 => swizzle::RG01,
        3 => swizzle::RGB1,
        _ => swizzle::RGBA,
    }
}

fn build_viewport(pass_vp: [f32; 4], scissor: [f32; 4], rt_w: u32, rt_h: u32) -> Option<Viewport> {
    let fw = rt_w as f32;
    let fh = rt_h as f32;
    let (vx, vy, vw, vh) = if pass_vp[2] > 0.0 && pass_vp[3] > 0.0 && pass_vp.iter().all(|v| v.is_finite()) {
        (pass_vp[0], pass_vp[1], pass_vp[2], pass_vp[3])
    } else {
        (0.0, 0.0, fw, fh)
    };
    let clip_minx = vx.clamp(0.0, fw);
    let clip_miny = vy.clamp(0.0, fh);
    let clip_maxx = (vx + vw).clamp(clip_minx, fw);
    let clip_maxy = (vy + vh).clamp(clip_miny, fh);

    let (mut s_min_x, mut s_min_y, mut s_max_x, mut s_max_y) = (
        clip_minx.floor().clamp(0.0, (rt_w.saturating_sub(1)) as f32) as u16,
        clip_miny.floor().clamp(0.0, (rt_h.saturating_sub(1)) as f32) as u16,
        (clip_maxx.ceil() as u32).saturating_sub(1).min(rt_w.saturating_sub(1)) as u16,
        (clip_maxy.ceil() as u32).saturating_sub(1).min(rt_h.saturating_sub(1)) as u16,
    );

    if scissor.iter().all(|v| v.is_finite()) {
        let sx0 = scissor[0].max(0.0).floor() as u32;
        let sy0 = scissor[1].max(0.0).floor() as u32;
        let sx1 = (scissor[0] + scissor[2]).max(0.0).ceil() as u32;
        let sy1 = (scissor[1] + scissor[3]).max(0.0).ceil() as u32;
        if sx1 <= sx0 || sy1 <= sy0 || sx0 >= rt_w || sy0 >= rt_h {
            return None;
        }
        s_min_x = s_min_x.max(sx0.min(rt_w - 1) as u16);
        s_min_y = s_min_y.max(sy0.min(rt_h - 1) as u16);
        s_max_x = s_max_x.min(sx1.saturating_sub(1).min(rt_w - 1) as u16);
        s_max_y = s_max_y.min(sy1.saturating_sub(1).min(rt_h - 1) as u16);
        if s_min_x > s_max_x || s_min_y > s_max_y {
            return None;
        }
    }

    Some(Viewport {
        clip_minx,
        clip_miny,
        clip_maxx,
        clip_maxy,
        clip_minz: 0.0,
        clip_maxz: 1.0,
        scissor_min_x: s_min_x,
        scissor_min_y: s_min_y,
        scissor_max_x: s_max_x,
        scissor_max_y: s_max_y,
    })
}

impl<M: Mmio + Send, A: GpuAlloc + Send, C: Clock + Send, I: InputPoller> Gpu
    for MaliBackend<M, A, C, I>
{
    fn texture_create(&mut self, s: &mut Session, id: Id, t: &mut TextureObj) -> Result<(), String> {
        let Some((mali_format, swiz, bpp)) = map_hal_format(t.format) else {
            return Err(format!("MaliBackend: unsupported texture format {}", format::name(t.format)));
        };
        let w = t.w.max(1);
        let h = t.h.max(1);
        if w > 4096 || h > 4096 {
            return Err(format!("MaliBackend: texture {w}x{h} exceeds 4096 limit"));
        }
        let stride = (w * bpp).next_multiple_of(16);
        let alloc_bytes = ((stride as usize) * (h as usize)).max(PAGE_SIZE);
        let buf = self
            .dev
            .alloc
            .alloc_gpu(alloc_bytes, PAGE_SIZE)
            .ok_or("MaliBackend: texture DMA allocation failed")?;
        if let Err(e) = self
            .dev
            .mmu
            .map_buf_identity(&mut self.dev.alloc, &buf, MapFlags::DMA_RW)
        {
            self.dev.alloc.free_gpu(buf);
            return Err(format!("MaliBackend: texture MMU map failed: {e:?}"));
        }
        self.mmu_dirty = true;
        t.bytes = buf.len as u64;
        if let Some(old) = self.textures.insert(
            (s.id, id),
            MaliTex { w, h, format: t.format, mali_format, swizzle: swiz, bpp, stride, buf },
        ) {
            self.dev.alloc.free_gpu(old.buf);
        }
        Ok(())
    }

    fn texture_update(
        &mut self,
        s: &mut Session,
        id: Id,
        _t: &TextureObj,
        mip: u16,
        rect: [u32; 4],
        layer: u32,
        data: &[u8],
    ) {
        if mip != 0 || layer != 0 {
            return;
        }
        let Some(tex) = self.textures.get(&(s.id, id)) else { return };
        let [rx, ry, rw, rh] = rect;
        if rw == 0 || rh == 0 || rx + rw > tex.w || ry + rh > tex.h {
            return;
        }
        let row_bytes = (rw * tex.bpp) as usize;
        if data.len() < row_bytes * (rh as usize) {
            return;
        }
        let buf = tex.buf;
        let stride = tex.stride as usize;
        let x_off = (rx * tex.bpp) as usize;
        if rx == 0 && rw == tex.w && row_bytes == stride {
            self.dev
                .alloc
                .write_buf(&buf, (ry as usize) * stride, &data[..row_bytes * (rh as usize)]);
        } else {
            for y in 0..rh as usize {
                let src = &data[y * row_bytes..(y + 1) * row_bytes];
                let dst_off = ((ry as usize) + y) * stride + x_off;
                self.dev.alloc.write_buf(&buf, dst_off, src);
            }
        }
    }

    fn texture_destroy(&mut self, sid: u32, id: Id) {
        if let Some(tex) = self.textures.remove(&(sid, id)) {
            self.dev.alloc.free_gpu(tex.buf);
        }
    }

    fn texture_readback(&mut self, s: &mut Session, id: Id, req: u32, rect: [u32; 4]) {
        let Some(tex) = self.textures.get(&(s.id, id)) else {
            s.events.readback(req, readback::STALE, [0; 4], None);
            return;
        };
        let [rx, ry, rw, rh] = rect;
        if rw == 0 || rh == 0 || rx + rw > tex.w || ry + rh > tex.h {
            s.events.readback(req, readback::FAILED, rect, None);
            return;
        }
        let row_bytes = (rw * tex.bpp) as usize;
        let mut out = vec![0u8; row_bytes * (rh as usize)];
        for y in 0..rh as usize {
            let src_off = ((ry as usize) + y) * (tex.stride as usize) + (rx * tex.bpp) as usize;
            self.dev
                .alloc
                .read_buf(&tex.buf, src_off, &mut out[y * row_bytes..(y + 1) * row_bytes]);
        }
        if tex.format == format::BGRA8 {
            for px in out.chunks_exact_mut(4) {
                px.swap(0, 2);
            }
        }
        let status = if matches!(tex.format, format::RGBA8 | format::BGRA8) {
            readback::OK
        } else {
            readback::NATIVE
        };
        s.events.readback(req, status, rect, Some(Lease::from_vec(out, 0)));
    }

    fn texture_share(&mut self, s: &mut Session, id: Id) {
        let handle = self
            .textures
            .get(&(s.id, id))
            .map_or(0, |t| t.buf.pa);
        s.events.texture_shared(id, handle);
    }

    fn texture_import(&mut self, _s: &mut Session, _id: Id, _handle: u64, _kind: u32) -> Option<TextureObj> {
        None
    }

    fn buffer_create(&mut self, s: &mut Session, id: Id, b: &mut BufferObj) -> Result<(), String> {
        let kind = b.kind & buffer_kind::KIND_MASK;
        let size = b.size;
        let entry = if kind == buffer_kind::UNIFORM {
            MaliBuf { size, buf: None, cpu: Some(vec![0u8; size as usize]) }
        } else {
            let alloc_len = (size as usize).max(PAGE_SIZE);
            let gpu_buf = self
                .dev
                .alloc
                .alloc_gpu(alloc_len, PAGE_SIZE)
                .ok_or("MaliBackend: buffer DMA allocation failed")?;
            let flags = if kind == buffer_kind::STORAGE {
                MapFlags::DMA_RW
            } else {
                MapFlags::DMA_RO
            };
            if let Err(e) = self.dev.mmu.map_buf_identity(&mut self.dev.alloc, &gpu_buf, flags) {
                self.dev.alloc.free_gpu(gpu_buf);
                return Err(format!("MaliBackend: buffer MMU map failed: {e:?}"));
            }
            self.mmu_dirty = true;
            b.bytes = gpu_buf.len as u64;
            MaliBuf { size, buf: Some(gpu_buf), cpu: None }
        };
        if let Some(old) = self.buffers.insert((s.id, id), entry) {
            if let Some(buf) = old.buf {
                self.dev.alloc.free_gpu(buf);
            }
        }
        Ok(())
    }

    fn buffer_update_parts(&mut self, s: &mut Session, id: Id, _b: &mut BufferObj, parts: BufferParts<'_>) {
        let Some(entry) = self.buffers.get_mut(&(s.id, id)) else { return };
        // SAFETY: `parts` borrows caller memory valid for this `hal_submit` call.
        for (off, slice) in unsafe { parts.iter() } {
            let off = off as usize;
            if let Some(cpu) = entry.cpu.as_mut() {
                if let Some(dst) = cpu.get_mut(off..off.saturating_add(slice.len())) {
                    dst.copy_from_slice(slice);
                }
            }
            if let Some(gpu_buf) = entry.buf {
                if off.saturating_add(slice.len()) <= gpu_buf.len {
                    self.dev.alloc.write_buf(&gpu_buf, off, slice);
                }
            }
        }
    }

    fn buffer_destroy(&mut self, sid: u32, id: Id) {
        if let Some(old) = self.buffers.remove(&(sid, id)) {
            if let Some(buf) = old.buf {
                self.dev.alloc.free_gpu(buf);
            }
        }
    }

    fn buffer_evictable(&mut self, _sid: u32, _id: Id) {}

    fn pipeline_create(
        &mut self,
        s: &mut Session,
        id: Id,
        dialect: u32,
        blob: &PipelineBlob,
        _attr: Attr,
    ) -> PipeStatus {
        if dialect != dialect::MIDGARD {
            return PipeStatus::Failed(format!("MaliBackend expects dialect::MIDGARD, got {dialect}"));
        }
        let bin = match MaliDrawBinary::decode(blob.code) {
            Ok(b) => b,
            Err(e) => return PipeStatus::Failed(format!("MKPMAL1 decode failed: {e}")),
        };
        let vs_len = bin.vertex.code_bytes.len().max(PAGE_SIZE);
        let fs_len = bin.fragment.code_bytes.len().max(PAGE_SIZE);
        let Some(vs_buf) = self.dev.alloc.alloc_gpu(vs_len, PAGE_SIZE) else {
            return PipeStatus::Failed("MaliBackend: vertex shader DMA OOM".into());
        };
        let Some(fs_buf) = self.dev.alloc.alloc_gpu(fs_len, PAGE_SIZE) else {
            self.dev.alloc.free_gpu(vs_buf);
            return PipeStatus::Failed("MaliBackend: fragment shader DMA OOM".into());
        };
        self.dev.alloc.write_buf(&vs_buf, 0, &bin.vertex.code_bytes);
        self.dev.alloc.write_buf(&fs_buf, 0, &bin.fragment.code_bytes);
        if let Err(e) = self.dev.mmu.map_buf_identity(&mut self.dev.alloc, &vs_buf, MapFlags::SHADER_RX) {
            self.dev.alloc.free_gpu(vs_buf);
            self.dev.alloc.free_gpu(fs_buf);
            return PipeStatus::Failed(format!("MaliBackend: vertex shader MMU map failed: {e:?}"));
        }
        if let Err(e) = self.dev.mmu.map_buf_identity(&mut self.dev.alloc, &fs_buf, MapFlags::SHADER_RX) {
            self.dev.alloc.free_gpu(vs_buf);
            self.dev.alloc.free_gpu(fs_buf);
            return PipeStatus::Failed(format!("MaliBackend: fragment shader MMU map failed: {e:?}"));
        }
        self.mmu_dirty = true;

        let vs_stage = MaliStageCode {
            code_va: vs_buf.pa,
            first_tag: bin.vertex.first_tag as u8,
            work_reg_count: bin.vertex.work_reg_count,
            uniform_reg_count: bin.vertex.uniform_reg_count,
            uses_discard: false,
            reads_fragcoord: false,
        };
        let fs_stage = MaliStageCode {
            code_va: fs_buf.pa,
            first_tag: bin.fragment.first_tag as u8,
            work_reg_count: bin.fragment.work_reg_count,
            uniform_reg_count: bin.fragment.uniform_reg_count,
            uses_discard: bin.fragment.uses_discard,
            reads_fragcoord: bin.fragment.reads_fragcoord,
        };
        let copies = bin.bank_copies();
        let vary_meta: Vec<AttributeMeta> = bin
            .varyings
            .iter()
            .map(|v| {
                AttributeMeta::new(
                    1,
                    MaliFormat::f32_lanes(v.lanes),
                    swizzle_for_lanes(v.lanes),
                    v.byte_offset,
                )
            })
            .collect();
        let varying_stride = bin.varying_stride_bytes();
        let samplers: Vec<Sampler> = bin
            .textures
            .iter()
            .map(|t| Sampler::new(t.filter, t.wrap, t.wrap))
            .collect();

        if let Some(old) = self.pipelines.insert(
            (s.id, id),
            MaliPipe {
                bin,
                copies,
                vs_buf,
                fs_buf,
                vs_stage,
                fs_stage,
                vary_meta,
                varying_stride,
                blend_flags: blob.desc.blend,
                samplers,
            },
        ) {
            self.dev.alloc.free_gpu(old.vs_buf);
            self.dev.alloc.free_gpu(old.fs_buf);
        }
        PipeStatus::Ready
    }

    fn pipeline_destroy(&mut self, sid: u32, id: Id) -> bool {
        if let Some(old) = self.pipelines.remove(&(sid, id)) {
            self.dev.alloc.free_gpu(old.vs_buf);
            self.dev.alloc.free_gpu(old.fs_buf);
        }
        false
    }

    fn frame(
        &mut self,
        s: &mut Session,
        sid: u32,
        _target: Id,
        _kind: u32,
        packet: u32,
        view: &CmdView,
        now: u64,
    ) -> Option<SubmittedFrame> {
        let pkt = view.frames.get(packet as usize)?;
        let passes_start = pkt.passes.off as usize;
        let passes_end = passes_start.checked_add(pkt.passes.len as usize)?;
        let passes = view.passes.get(passes_start..passes_end)?;
        let uniform_stream = exec::packet_uniforms(view, pkt)?;

        let frame = pkt.frame;
        s.frame = frame;
        let mut window_drawn = false;
        let mut deps: Vec<LentRef> = Vec::new();
        let mut total_draws_in_frame = 0u64;

        for pass in passes {
            if pass.kind != pass_kind::DRAW {
                continue;
            }
            let (rt_pa, rt_w, rt_h, rt_stride, rt_fmt) = if pass.color.iter().all(Id::is_none) {
                window_drawn = true;
                (self.fb.buf.pa, self.fb.width, self.fb.height, self.fb.stride_bytes, self.fb.format)
            } else {
                let cid = pass.color[0];
                let Some(tex) = self.textures.get(&(sid, cid)) else {
                    s.stale();
                    continue;
                };
                s.ledger.touch(Kind::Texture, cid.index, cid.gen, frame, now);
                let fmt = if tex.format == format::BGRA8 {
                    ColorTargetFormat::Bgra8888Linear
                } else {
                    ColorTargetFormat::Rgba8888Linear
                };
                (tex.buf.pa, tex.w, tex.h, tex.stride, fmt)
            };

            let clear_rgba = (pass.load[0] == pass_load::CLEAR).then_some(pass.clear[0]);
            let Some(pass_uni) = exec::uniform_slice(uniform_stream, pass.uniforms, UNIFORM_ALIGN) else {
                s.bad();
                continue;
            };

            let draws_start = pass.draws.off as usize;
            let Some(draws_end) = draws_start.checked_add(pass.draws.len as usize) else {
                s.bad();
                continue;
            };
            let Some(pass_draws) = view.draws.get(draws_start..draws_end) else {
                s.bad();
                continue;
            };

            let mut cbuf_cursor = 0usize;
            let mut prepared: Vec<PreparedDraw> = Vec::with_capacity(pass_draws.len());

            for d in pass_draws {
                let Some(pipe) = self.pipelines.get(&(sid, d.pipeline)) else {
                    s.stats.skipped_draws += 1;
                    continue;
                };
                let Some(vb) = self.buffers.get(&(sid, d.vb)).and_then(|b| b.buf.map(|g| (b.size, g))) else {
                    s.stats.skipped_draws += 1;
                    continue;
                };

                // Resolve uniform blocks for `cbuf0`.
                let mut blocks: [&[u8]; block::COUNT] = [&[]; block::COUNT];
                blocks[usize::from(block::PASS)] = pass_uni;
                let mut uni_ok = true;
                for slot in 0..4 {
                    match exec::uniform_slice(uniform_stream, d.uniforms[slot], UNIFORM_ALIGN) {
                        Some(slice) => blocks[1 + slot] = slice,
                        None => {
                            uni_ok = false;
                            break;
                        }
                    }
                }
                if !uni_ok {
                    s.bad();
                    s.stats.skipped_draws += 1;
                    continue;
                }
                for (i, &uid) in d.ubufs.iter().enumerate() {
                    if !uid.is_none() {
                        if let Some(cpu) = self.buffers.get(&(sid, uid)).and_then(|b| b.cpu.as_deref()) {
                            blocks[usize::from(block::UBUF0) + i] = cpu;
                        }
                    }
                }

                // Resolve textures (supporting both session-owned textures and lent HOST font atlases).
                let bound_tex_ids: Vec<Id> = buffers::read_ids(view.arena, d.tex).collect();
                let mut mali_textures: Vec<Texture2d> = Vec::with_capacity(pipe.bin.textures.len());
                let mut tex_sizes: Vec<[f32; 2]> = Vec::with_capacity(pipe.bin.textures.len());
                for pt in &pipe.bin.textures {
                    let tid = bound_tex_ids.get(pt.slot as usize).copied().unwrap_or(Id::NONE);
                    let tex = if tid.is_none() {
                        &self.dummy_tex
                    } else {
                        match exec::lent_state(s, sid, tid) {
                            LentState::Own => {
                                s.ledger.touch(Kind::Texture, tid.index, tid.gen, frame, now);
                                self.textures.get(&(sid, tid)).unwrap_or(&self.dummy_tex)
                            }
                            LentState::Lent(lref) => {
                                deps.push(lref);
                                self.textures
                                    .get(&(lref.child, lref.tex))
                                    .unwrap_or(&self.dummy_tex)
                            }
                            LentState::Dead => &self.dummy_tex,
                        }
                    };
                    mali_textures.push(Texture2d::new_linear(
                        tex.w as u16,
                        tex.h as u16,
                        tex.mali_format,
                        tex.swizzle,
                        tex.buf.pa,
                        tex.stride,
                    ));
                    tex_sizes.push([tex.w as f32, tex.h as f32]);
                }

                // Pack `cbuf0` into the 256-byte aligned GPU uniform arena.
                let Ok(mut bank) = pipe.bin.pack_bank(&pipe.copies, &blocks, &tex_sizes) else {
                    s.stats.skipped_draws += 1;
                    continue;
                };
                let bank_aligned_len = bank.len().next_multiple_of(16);
                if bank.len() < bank_aligned_len {
                    bank.resize(bank_aligned_len, 0);
                }
                let bank_off = cbuf_cursor.next_multiple_of(UBO_ALIGN);
                let vs_stage = pipe.vs_stage;
                let fs_stage = pipe.fs_stage;
                let vary_meta = pipe.vary_meta.clone();
                let varying_stride = pipe.varying_stride;
                let samplers = pipe.samplers.clone();
                let blend_flags = pipe.blend_flags;
                let geom_words = pipe.bin.geometry_words as u32;
                let inst_words = pipe.bin.instance_words as u32;
                let needs_ubo = pipe.bin.vertex.ubo_count > 0 || pipe.bin.fragment.ubo_count > 0;

                let cbuf_slice = if !bank.is_empty() {
                    let end = bank_off + bank_aligned_len;
                    if self.ensure_cbuf_capacity(end).is_err() {
                        s.stats.skipped_draws += 1;
                        continue;
                    }
                    self.dev.alloc.write_buf(&self.cbuf_arena, bank_off, &bank);
                    cbuf_cursor = end;
                    Some((bank_off, bank_aligned_len, needs_ubo))
                } else {
                    None
                };

                // Geometry & index buffer setup.
                let geom_stride = geom_words * 4;
                let inst_stride = inst_words * 4;
                let (vertex_count, draw_start, index_buf) = if !d.ib.is_none() {
                    let Some(ib_gpu) = self.buffers.get(&(sid, d.ib)).and_then(|b| b.buf) else {
                        s.stats.skipped_draws += 1;
                        continue;
                    };
                    let idx_count = d.index[1];
                    if idx_count == 0 {
                        continue;
                    }
                    let (idx_ty, elem_bytes) = if d.flags & Draw::INDEX_U32 != 0 {
                        (IndexType::Uint32, 4u64)
                    } else {
                        (IndexType::Uint16, 2u64)
                    };
                    let idx_va = ib_gpu.pa + u64::from(d.index[0]) * elem_bytes;
                    let vcount = if geom_stride > 0 {
                        ((vb.0 as u32) / geom_stride).max(1)
                    } else {
                        idx_count
                    };
                    (vcount, 0u32, Some((idx_va, idx_ty, idx_count)))
                } else {
                    let vcount = d.index[1];
                    if vcount == 0 {
                        continue;
                    }
                    (vcount, d.index[0], None)
                };

                // Viewport & scissor clipping.
                let Some(vp) = build_viewport(pass.viewport, d.scissor, rt_w, rt_h) else {
                    continue;
                };

                // Blend mode.
                let blend = if d.flags & Draw::BLEND == 0 || blend_flags & pipeline_blend::RAW != 0 {
                    BlendMode::Opaque
                } else if blend_flags & pipeline_blend::ADD != 0 {
                    BlendMode::Additive
                } else {
                    BlendMode::PremultipliedAlpha
                };

                // Midgard invocation vertex shift (`ceil_log2(vertex_count)`), matching `pack_invocations`.
                let v_shift = (32 - (vertex_count.max(1) - 1).leading_zeros()).min(31) as u8;

                // Instance runs.
                let runs: Vec<[u32; 2]> = if d.inst_ranges.len > 0 {
                    buffers::read_pairs(view.arena, d.inst_ranges).collect()
                } else {
                    vec![[d.inst.off, d.inst.count]]
                };

                let inst_gpu = if inst_words > 0 {
                    let Some(ig) = self.buffers.get(&(sid, d.inst.id)).and_then(|b| b.buf.map(|g| (b.size, g))) else {
                        s.stats.skipped_draws += 1;
                        continue;
                    };
                    Some(ig)
                } else {
                    None
                };

                // Pre-build attribute metadata (buffer 0 = geometry, buffer 1 = instances).
                let mut base_meta = Vec::new();
                let mut rem = geom_words;
                let mut off = 0u32;
                while rem > 0 {
                    let lanes = rem.min(4) as u8;
                    base_meta.push(AttributeMeta::new(0, MaliFormat::f32_lanes(lanes), swizzle_for_lanes(lanes), off));
                    rem -= u32::from(lanes);
                    off += 16;
                }
                let mut rem = inst_words;
                let mut off = 0u32;
                while rem > 0 {
                    let lanes = rem.min(4) as u8;
                    base_meta.push(AttributeMeta::new(1, MaliFormat::f32_lanes(lanes), swizzle_for_lanes(lanes), off));
                    rem -= u32::from(lanes);
                    off += 16;
                }

                // Touch ledger for pipeline & buffers.
                s.ledger.touch(Kind::Pipeline, d.pipeline.index, d.pipeline.gen, frame, now);
                for bid in [d.vb, d.ib, d.inst.id].into_iter().chain(d.ubufs) {
                    if !bid.is_none() && self.buffers.contains_key(&(sid, bid)) {
                        s.ledger.touch(Kind::Buffer, bid.index, bid.gen, frame, now);
                    }
                }

                let mut emitted_any = false;
                for [first_row, row_count] in runs {
                    let instances = if inst_words == 0 { row_count.max(1) } else { row_count };
                    if instances == 0 {
                        continue;
                    }
                    let mut attrs = Vec::with_capacity(2);
                    attrs.push(AttributeBuffer::linear(vb.1.pa, geom_stride.max(4), vb.0 as u32));
                    if let Some((inst_size, inst_buf)) = inst_gpu {
                        let byte_off = u64::from(first_row) * u64::from(inst_stride);
                        if byte_off >= inst_size {
                            continue;
                        }
                        let avail = (inst_size - byte_off).min(u64::from(u32::MAX)) as u32;
                        attrs.push(AttributeBuffer::instanced_pot(
                            inst_buf.pa + byte_off,
                            inst_stride,
                            avail,
                            v_shift,
                        ));
                    }
                    prepared.push(PreparedDraw {
                        vs_stage,
                        fs_stage,
                        vertex_count,
                        instance_count: instances,
                        draw_start,
                        index_buf,
                        attrs,
                        attr_meta: base_meta.clone(),
                        vary_meta: vary_meta.clone(),
                        varying_stride,
                        cbuf_slice,
                        textures: mali_textures.clone(),
                        samplers: samplers.clone(),
                        blend,
                        viewport: Some(vp),
                    });
                    emitted_any = true;
                }
                if emitted_any {
                    s.stats.draws += 1;
                    total_draws_in_frame += 1;
                }
            }

            // Flush any newly mapped shaders/buffers/textures in AS0 before hardware submission.
            self.flush_mmu_if_dirty();

            // Submit the pass directly to hardware ARM Mali-T860 MP4!
            let submit_res = if !prepared.is_empty() {
                let cbuf_base = self.cbuf_arena.pa;
                let ubo_tables: Vec<Vec<(u64, usize)>> = prepared
                    .iter()
                    .map(|p| match p.cbuf_slice {
                        Some((off, len, true)) => vec![(cbuf_base + off as u64, len)],
                        _ => Vec::new(),
                    })
                    .collect();
                let calls: Vec<MaliDrawCall<'_>> = prepared
                    .iter()
                    .zip(&ubo_tables)
                    .map(|(p, ubos)| MaliDrawCall {
                        vertex_shader: p.vs_stage,
                        fragment_shader: p.fs_stage,
                        draw_mode: DrawMode::Triangles,
                        vertex_count: p.vertex_count,
                        instance_count: p.instance_count,
                        draw_start: p.draw_start,
                        index_buf: p.index_buf,
                        attributes: &p.attrs,
                        attribute_meta: &p.attr_meta,
                        varying_meta: &p.vary_meta,
                        varying_stride: p.varying_stride,
                        push_uniforms_va: p.cbuf_slice.map_or(0, |(off, _, _)| cbuf_base + off as u64),
                        ubos: ubos.as_slice(),
                        textures: &p.textures,
                        samplers: &p.samplers,
                        blend: p.blend,
                        viewport: p.viewport,
                    })
                    .collect();
                self.dev.submit_frame(
                    &self.clock,
                    rt_pa,
                    rt_w,
                    rt_h,
                    rt_stride,
                    rt_fmt,
                    clear_rgba,
                    &calls,
                )
            } else if let Some(clear) = clear_rgba {
                self.dev
                    .submit_clear(&self.clock, rt_pa, rt_w, rt_h, rt_stride, rt_fmt, clear)
            } else {
                Ok(())
            };

            if let Err(err) = submit_res {
                SUBMIT_ERRORS.fetch_add(1, Ordering::Relaxed);
                eprintln!("[hal-mali] hardware submit error (frame {frame}): {err:?}");
            }
        }

        s.stats.frames += 1;
        FRAMES_SUBMITTED.fetch_add(1, Ordering::Relaxed);
        DRAWS_SUBMITTED.fetch_add(total_draws_in_frame, Ordering::Relaxed);
        Some(SubmittedFrame { deps, window: window_drawn })
    }

    fn completes_inline(&self) -> bool {
        true
    }

    fn snapshot(&mut self, s: &mut Session, _window: Id, req: u32) {
        let px = self.read_fb_rgba();
        s.events.readback(
            req,
            readback::OK,
            [0, 0, px.w, px.h],
            Some(Lease::from_vec(px.rgba, 0)),
        );
    }

    fn window_closed(&mut self, _sid: u32, _id: Id) {}
}

impl<M: Mmio + Send, A: GpuAlloc + Send, C: Clock + Send, I: InputPoller> Backend
    for MaliBackend<M, A, C, I>
{
    fn info(&self) -> HalInfo {
        let mut info = HalInfo {
            backend: backend_id::MALI,
            dialect: dialect::MIDGARD,
            flags: info_flags::DIRECT_DISPLAY | info_flags::DISPLAY_CLOCK,
            formats: (1 << format::RGBA8)
                | (1 << format::BGRA8)
                | (1 << format::R8)
                | (1 << format::RG8)
                | (1 << format::RGBA32F)
                | (1 << format::DEPTH32F),
            msaa: 1,
            dpi: 1.0,
            max_texture: 4096,
            max_window: [self.fb.width, self.fb.height],
            max_buffer: 64 << 20,
            working_set: 128 << 20,
            vendor_id: 0x13b5,
            device_kind: device_kind::INTEGRATED,
            uniform_align: UNIFORM_ALIGN,
            ..Default::default()
        };
        info.set_device_name("ARM Mali-T860 MP4");
        info
    }

    fn submit(&mut self, world: &mut World, session: u32, view: &CmdView) {
        exec::submit(self, world, session, view);
    }

    fn step(&mut self, world: &mut World, session: u32) {
        exec::step_timers(world, session);
        self.drain_input(world, session);

        // Drive ~60 Hz display clock (`FrameReady`) for open windows in this session.
        let now = world.now();
        if self.next_display_tick == 0 {
            self.next_display_tick = now + DISPLAY_PERIOD_NS;
        }
        if now >= self.next_display_tick {
            self.next_display_tick = now + DISPLAY_PERIOD_NS;
            if let Some(s) = world.session_mut(session) {
                s.events.set_time(now);
                let wins = s.windows.keys_of(session);
                for win in wins {
                    if s.windows
                        .get(session, win)
                        .is_ok_and(|w| w.val.kind & 0xff != window_kind::BADGE)
                    {
                        s.events.frame_ready(win, self.next_display_tick);
                    }
                }
            }
        }
    }

    fn next_due(&self, world: &World, session: u32) -> Option<u64> {
        let timer_due = exec::next_timer(world, session);
        let has_window = world
            .session(session)
            .is_some_and(|s| !s.windows.keys_of(session).is_empty());
        let display_due = (has_window && self.next_display_tick > 0).then_some(self.next_display_tick);
        match (timer_due, display_due) {
            (Some(a), Some(b)) => Some(a.min(b)),
            (a, b) => a.or(b),
        }
    }

    fn window_pixels(&mut self, _world: &mut World, _session: u32, _window: Option<Id>) -> Option<Pixels> {
        Some(self.read_fb_rgba())
    }

    fn host_gpu(&mut self) -> Option<&mut dyn Gpu> {
        Some(self)
    }

    fn session_opened(&mut self, _world: &mut World, session: u32) {
        if session != makepad_hal::session::HOST {
            self.active_session = Some(session);
        }
    }

    fn session_closed(&mut self, world: &mut World, session: u32) {
        if self.active_session == Some(session) {
            self.active_session = None;
        }
        let tex_keys: Vec<(u32, Id)> = self.textures.keys().copied().filter(|(s, _)| *s == session).collect();
        for k in tex_keys {
            if let Some(t) = self.textures.remove(&k) {
                self.dev.alloc.free_gpu(t.buf);
            }
        }
        let buf_keys: Vec<(u32, Id)> = self.buffers.keys().copied().filter(|(s, _)| *s == session).collect();
        for k in buf_keys {
            if let Some(b) = self.buffers.remove(&k) {
                if let Some(buf) = b.buf {
                    self.dev.alloc.free_gpu(buf);
                }
            }
        }
        let pipe_keys: Vec<(u32, Id)> = self.pipelines.keys().copied().filter(|(s, _)| *s == session).collect();
        for k in pipe_keys {
            if let Some(p) = self.pipelines.remove(&k) {
                self.dev.alloc.free_gpu(p.vs_buf);
                self.dev.alloc.free_gpu(p.fs_buf);
            }
        }
        exec::free_session(world, session);
    }

    fn before_exit(&mut self) {
        let textures = core::mem::take(&mut self.textures);
        for (_, t) in textures {
            self.dev.alloc.free_gpu(t.buf);
        }
        let buffers = core::mem::take(&mut self.buffers);
        for (_, b) in buffers {
            if let Some(buf) = b.buf {
                self.dev.alloc.free_gpu(buf);
            }
        }
        let pipelines = core::mem::take(&mut self.pipelines);
        for (_, p) in pipelines {
            self.dev.alloc.free_gpu(p.vs_buf);
            self.dev.alloc.free_gpu(p.fs_buf);
        }
        self.dev.alloc.free_gpu(self.dummy_tex.buf);
        self.dev.alloc.free_gpu(self.cbuf_arena);
        if self.fb.owned {
            self.dev.alloc.free_gpu(self.fb.buf);
        }
    }
}
