//! Hardware Intel Gen12 / Xe-LP / Xe-HPG / Xe-LPG / Xe2 backend for `makepad-hal` on MakepadOS.
//!
//! Drives Intel Tiger/Rocket/Alder/Raptor Lake (`Gen12XeLp`), Arc Alchemist (`XeHpg`),
//! Meteor/Arrow Lake (`XeLpg`), Lunar Lake / Panther Lake (`Xe2Lpg`), and Arc Battlemage (`Xe2Hpg`)
//! directly via `makepad_os_intel::IntelDevice` (Forcewake, `GMD_ID`, BAR0 GGTT + 4-level 48-bit
//! PPGTT with strict GPU W^X, `RCS0`/`BCS0`/`CCS0` rings + Execlists/GuC CTB, `XY_FAST_COLOR_BLT`,
//! `3DSTATE_*` + `3DPRIMITIVE`, and Intel Display Pipe A..D atomic `PLANE_SURF` VSync flips)
//! and `makepad_os_intel_isa` (`MKPINT1` compiled 128-bit EU/XVE draw shaders).
//!
//! Zero software rasterizer: every pass and draw call executes on Intel GPU hardware (or
//! `makepad_os_intel::mock_hw::MockIntelHw` in host integration tests).

use crate::hal_pci_window::{self, Channels, DisplayWindows, Surface};
use makepad_hal::buffers::{self, CmdView, PipelineBlob};
use makepad_hal::direct::{normalize_modes, single_screen_snapshot, LinuxDisplayOutput, LinuxDisplaySnapshot};
#[cfg(target_os = "linux")]
use makepad_hal::direct::{match_mode_rate, parse_mode_string, DisplayCommand, DisplayPacing};
use makepad_hal::exec::{self, Gpu, LentState, PipeStatus, SubmittedFrame};
use makepad_hal::lease::Lease;
use makepad_hal::ledger::Kind;
use makepad_hal::session::{BufferObj, LentRef, Session, TextureObj, World, HOST};
use makepad_hal::types::*;
use makepad_hal::{Backend, BackendCtx, FastMap, Hal, Pixels, WindowRead};
use makepad_os_core::abi::{
    KernelPalTable, PciDeviceDesc, PixelFormat, VirtioInputEvent, DMA_FLAG_CACHE_WC, EV_ABS,
    EV_KEY, EV_REL, EV_SYN,
};
use makepad_os_core::drv::{Clock, Mmio};
use makepad_os_core::pci::{
    PCI_CLASS_DISPLAY, PCI_CMD_BUS_MASTER, PCI_CMD_MEM_SPACE, PCI_COMMAND, PCI_VENDOR_INTEL,
};
use makepad_os_core::sync::ServiceWake;
use makepad_os_core::xhci::backoff::Backoff;
use makepad_os_intel::dev::IntelDevice;
use makepad_os_intel::eng3d::{
    BlendMode, ColorTargetFormat, DrawMode, IndexType, IntelDrawCall, IntelStageCode,
    RenderSurfaceState, RenderTarget, SamplerState, TexFormat, VertexBufferDesc, Viewport,
    UBO_ALIGN,
};
use makepad_os_intel::gtt::{PteFlags, PAGE_SIZE};
use makepad_os_intel::pci::{lookup_profile, IntelGpuGen};
use makepad_os_intel::{GpuAlloc, GpuBuf};
use makepad_os_intel_isa::binary::{block, BankCopy, IntelDrawBinary};
use makepad_os_intel_isa::isa::IntelArch;
use makepad_os_intel_isa::lower::InterpMode;
use std::ops::Range;
use std::sync::atomic::{AtomicU32, AtomicU64, Ordering};
use std::sync::Arc;

/// Required alignment for HAL uniform stream slices (uploaded at `UBO_ALIGN = 256`).
const UNIFORM_ALIGN: u32 = 16;

/// Target display pacing interval (~60 Hz fallback when VSync wait is disabled).
const DISPLAY_PERIOD_NS: u64 = 16_666_667;
/// The rate frames are paced at, which the display inventory reports (the GOP mode's own
/// timing is not read yet).
const DISPLAY_HZ: f64 = 1e9 / DISPLAY_PERIOD_NS as f64;
/// Why the inventory refuses a mode other than the one the firmware set.
const NO_MODESET: &str = "Intel display modesetting waits for the GMBUS/DP-AUX and pipe timing spec: only the firmware's mode is shown";

/// Initial size of the reusable GPU uniform arena for per-frame `cbuf0` banks.
const CBUF_ARENA_INIT: usize = 64 * 1024;

// Verify HAL uniform slot ordering matches `IntelDrawBinary::block`.
const _: () = assert!(block::PASS == 0);
const _: () = assert!(block::DRAW_CALL == 1 + uniform_slot::DRAW_CALL as u16);
const _: () = assert!(block::DRAW_LIST == 1 + uniform_slot::DRAW_LIST as u16);
const _: () = assert!(block::DYN == 1 + uniform_slot::DYN as u16);
const _: () = assert!(block::SCOPE == 1 + uniform_slot::SCOPE as u16);

/// The wait before the first reset of a hung GPU. Each further one waits twice as long, until
/// the GPU ran for `RESET_CALM_NS`.
const RESET_NS: u64 = 100_000_000;
const RESET_CALM_NS: u64 = 60_000_000_000;

static FRAMES_SUBMITTED: AtomicU64 = AtomicU64::new(0);
static DRAWS_SUBMITTED: AtomicU64 = AtomicU64::new(0);
static FLIPS_SUBMITTED: AtomicU64 = AtomicU64::new(0);
static SUBMIT_ERRORS: AtomicU64 = AtomicU64::new(0);

#[cfg(feature = "selftest")]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct IntelStats {
    pub frames: u64,
    pub draws: u64,
    pub flips: u64,
    pub errors: u64,
}

#[cfg(feature = "selftest")]
pub fn stats() -> IntelStats {
    IntelStats {
        frames: FRAMES_SUBMITTED.load(Ordering::Relaxed),
        draws: DRAWS_SUBMITTED.load(Ordering::Relaxed),
        flips: FLIPS_SUBMITTED.load(Ordering::Relaxed),
        errors: SUBMIT_ERRORS.load(Ordering::Relaxed),
    }
}

/// Map a detected [`IntelGpuGen`] to the target EU/XVE compiler ISA [`IntelArch`].
pub const fn arch_for_gen(gen: IntelGpuGen) -> IntelArch {
    match gen {
        IntelGpuGen::Gen12XeLp => IntelArch::Gen12XeLp,
        IntelGpuGen::XeHpg | IntelGpuGen::XeLpg => IntelArch::XeHpg,
        IntelGpuGen::Xe2Lpg | IntelGpuGen::Xe2Hpg => IntelArch::Xe2,
    }
}

#[inline]
fn dma_barrier() {
    core::sync::atomic::fence(Ordering::SeqCst);
}

/// Bounds-checked volatile MMIO window over a kernel-mapped PCIe BAR sub-range
/// (BAR0 lower MMIO registers or BAR0 upper 64-bit GGTT PTE array).
#[derive(Clone, Copy)]
pub struct PalPciBarMmio {
    base_va: u64,
    size: u64,
}

impl PalPciBarMmio {
    pub const fn new(base_va: u64, size: u64) -> Self {
        Self { base_va, size }
    }
}

impl Mmio for PalPciBarMmio {
    fn r8(&self, off: u32) -> u8 {
        if u64::from(off) + 1 > self.size {
            return u8::MAX;
        }
        // SAFETY: `base_va..base_va + size` is a kernel-mapped PCIe BAR slice; bounds checked above.
        unsafe { ((self.base_va + u64::from(off)) as *const u8).read_volatile() }
    }

    fn r16(&self, off: u32) -> u16 {
        if u64::from(off) + 2 > self.size {
            return u16::MAX;
        }
        // SAFETY: `base_va..base_va + size` is a kernel-mapped PCIe BAR slice; bounds checked above.
        unsafe { ((self.base_va + u64::from(off)) as *const u16).read_volatile() }
    }

    fn r32(&self, off: u32) -> u32 {
        if u64::from(off) + 4 > self.size {
            return u32::MAX;
        }
        // SAFETY: `base_va..base_va + size` is a kernel-mapped PCIe BAR slice; bounds checked above.
        unsafe { ((self.base_va + u64::from(off)) as *const u32).read_volatile() }
    }

    fn r64(&self, off: u32) -> u64 {
        if u64::from(off) + 8 > self.size {
            return u64::MAX;
        }
        // SAFETY: Single 64-bit QWORD read (GGTT 64-bit PTE access); bounds checked above.
        unsafe { ((self.base_va + u64::from(off)) as *const u64).read_volatile() }
    }

    fn w8(&self, off: u32, v: u8) {
        if u64::from(off) + 1 > self.size {
            return;
        }
        // SAFETY: `base_va..base_va + size` is a kernel-mapped PCIe BAR slice; bounds checked above.
        unsafe { ((self.base_va + u64::from(off)) as *mut u8).write_volatile(v) }
    }

    fn w16(&self, off: u32, v: u16) {
        if u64::from(off) + 2 > self.size {
            return;
        }
        // SAFETY: `base_va..base_va + size` is a kernel-mapped PCIe BAR slice; bounds checked above.
        unsafe { ((self.base_va + u64::from(off)) as *mut u16).write_volatile(v) }
    }

    fn w32(&self, off: u32, v: u32) {
        if u64::from(off) + 4 > self.size {
            return;
        }
        // SAFETY: `base_va..base_va + size` is a kernel-mapped PCIe BAR slice; bounds checked above.
        unsafe { ((self.base_va + u64::from(off)) as *mut u32).write_volatile(v) }
    }

    fn w64(&self, off: u32, v: u64) {
        if u64::from(off) + 8 > self.size {
            return;
        }
        // SAFETY: Single 64-bit QWORD write for Intel GGTT PTE programming; bounds checked above.
        unsafe { ((self.base_va + u64::from(off)) as *mut u64).write_volatile(v) }
    }
}

/// Below this much time left a wait spins: a sleep would cost about what it saves.
const SPIN_WAIT_NS: u64 = 15_000;

/// Monotonic clock over `KernelPalTable` whose sleeps [`Self::waker`] ends. One thread waits on it.
pub struct PalClock {
    monotonic_ns: extern "C" fn() -> u64,
    futex_wait: extern "C" fn(*const u32, u32, i64) -> i32,
    futex_wake: extern "C" fn(*const u32, u32) -> u32,
    wake: Arc<ServiceWake>,
}

impl PalClock {
    pub fn new(pal: &KernelPalTable) -> Self {
        Self {
            monotonic_ns: pal.monotonic_ns, futex_wait: pal.futex_wait, futex_wake: pal.futex_wake,
            wake: Arc::default(),
        }
    }

    /// Ends the current or the next sleep. For a fence or vblank interrupt's thread, which calls
    /// it after the completion is visible and the interrupt source is enabled again.
    pub fn waker(&self) -> Arc<dyn Fn() + Send + Sync> {
        let (wake, futex_wake) = (self.wake.clone(), self.futex_wake);
        Arc::new(move || wake.notify(|word| { futex_wake(word, 1); }))
    }
}

impl Clock for PalClock {
    fn now_ns(&self) -> u64 {
        (self.monotonic_ns)()
    }

    /// Sleeps while at least `SPIN_WAIT_NS` is left, spins for the rest; never yields. Ends
    /// early only for a wake. The caller checks its condition between waits: a wake since the
    /// last wait ended prevents the sleep, so a completion after that check is not missed.
    fn wait(&self, ns: u64) {
        let start = self.now_ns();
        self.wake.wait(|word, armed| {
            // SAFETY: `word` is the atomic inside `self.wake`, which outlives this call.
            let state = unsafe { AtomicU32::from_ptr(word.cast_mut()) };
            while state.load(Ordering::Acquire) == armed {
                let left = ns.saturating_sub(self.now_ns().wrapping_sub(start));
                if left == 0 { break }
                // A thread in RT mode or with a kick pending is refused the sleep: look at the
                // clock again.
                if left >= SPIN_WAIT_NS {
                    (self.futex_wait)(word, armed, left.min(i64::MAX as u64) as i64);
                }
                core::hint::spin_loop();
            }
        });
    }
}

/// Coherent DMA allocator (`KernelPalTable::dma_alloc`/`dma_free`) + optional WC BAR2 (`GMADR`/`LMEM`).
pub struct PalIntelAlloc {
    pal: &'static KernelPalTable,
    lmem_va: u64,
    lmem_len: u64,
}

impl PalIntelAlloc {
    pub const fn new(pal: &'static KernelPalTable, lmem_va: u64, lmem_len: u64) -> Self {
        Self { pal, lmem_va, lmem_len }
    }
}

impl GpuAlloc for PalIntelAlloc {
    fn alloc_gpu(&mut self, size: usize, align: usize) -> Option<GpuBuf> {
        let align = align.max(PAGE_SIZE);
        let bytes = size.max(PAGE_SIZE).next_multiple_of(align);
        let mut va = 0u64;
        let mut pa = 0u64;
        let rc = (self.pal.dma_alloc)(bytes, DMA_FLAG_CACHE_WC, &mut va, &mut pa);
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

    fn lmem_size(&self) -> u64 {
        self.lmem_len
    }

    fn read_lmem(&self, offset: u64, dst: &mut [u8]) -> bool {
        if self.lmem_va == 0 || self.lmem_len == 0 {
            return false;
        }
        let Some(end) = offset.checked_add(dst.len() as u64) else {
            return false;
        };
        if end > self.lmem_len {
            return false;
        }
        if dst.is_empty() {
            return true;
        }
        dma_barrier();
        // SAFETY: `lmem_va..lmem_va + lmem_len` is a valid WC BAR2 mapping; bounds checked above.
        unsafe {
            core::ptr::copy_nonoverlapping(
                (self.lmem_va + offset) as *const u8,
                dst.as_mut_ptr(),
                dst.len(),
            );
        }
        true
    }

    fn write_lmem(&mut self, offset: u64, src: &[u8]) -> bool {
        if self.lmem_va == 0 || self.lmem_len == 0 {
            return false;
        }
        let Some(end) = offset.checked_add(src.len() as u64) else {
            return false;
        };
        if end > self.lmem_len {
            return false;
        }
        if src.is_empty() {
            return true;
        }
        // SAFETY: `lmem_va..lmem_va + lmem_len` is a valid WC BAR2 mapping; bounds checked above.
        unsafe {
            core::ptr::copy_nonoverlapping(
                src.as_ptr(),
                (self.lmem_va + offset) as *mut u8,
                src.len(),
            );
        }
        dma_barrier();
        true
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

/// All display-class functions, including headless 3D controllers.
pub fn find_all_intel_gpus(pal: &'static KernelPalTable) -> Vec<(u32, PciDeviceDesc, IntelArch)> {
    let mut found = Vec::new();
    if pal.version < 4 {
        return found;
    }
    let count = (pal.pci_device_count)();
    for idx in 0..count {
        let mut desc = PciDeviceDesc::default();
        if (pal.pci_device_info)(idx, &mut desc) == 0
            && desc.vendor_id == PCI_VENDOR_INTEL
            && desc.class == PCI_CLASS_DISPLAY
        {
            let arch = lookup_profile(desc.device_id)
                .map(|p| arch_for_gen(p.gen))
                .unwrap_or(IntelArch::XeHpg);
            found.push((idx, desc, arch));
        }
    }
    found
}

pub fn find_intel_gpu(pal: &'static KernelPalTable) -> Option<(u32, PciDeviceDesc, IntelArch)> {
    find_all_intel_gpus(pal).into_iter().next()
}

/// Returns true if an Intel display controller (`0x8086`, PCI class `0x03`) is present on this machine.
#[allow(dead_code)]
pub fn has_intel_gpu(pal: &'static KernelPalTable) -> bool {
    find_intel_gpu(pal).is_some()
}

/// Scanout framebuffer descriptor owned or borrowed by `IntelBackend`.
#[derive(Clone, Copy, Debug)]
pub struct FbTarget {
    pub buf: GpuBuf,
    /// 4 KiB-aligned GGTT scanout offset programmed into `PLANE_SURF_1` (`None` if unmapped).
    pub ggtt_offset: Option<u32>,
    pub width: u32,
    pub height: u32,
    pub stride_bytes: u32,
    pub format: ColorTargetFormat,
    /// True if allocated from `GpuAlloc` (freed on drop); false for the kernel's UEFI GOP `pal.fb`.
    pub owned: bool,
}

impl FbTarget {
    pub fn as_render_target(&self) -> RenderTarget {
        RenderTarget {
            gpu_va: self.buf.pa,
            width: self.width,
            height: self.height,
            stride_bytes: self.stride_bytes,
            format: self.format,
        }
    }
}

/// Scanout buffering policy for `IntelBackend`.
#[derive(Clone, Copy, Debug)]
pub enum ScanoutMode {
    /// Single target (UEFI GOP safe handoff or offscreen surface).
    Single(FbTarget),
    /// Double-buffered tear-free Intel Display scanout: renders into backbuffer, then atomically flips `PLANE_SURF`.
    DoubleBuffered {
        bufs: [FbTarget; 2],
        front_idx: usize,
        wait_vsync: bool,
    },
}

impl ScanoutMode {
    fn targets_mut(&mut self) -> &mut [FbTarget] {
        match self {
            Self::Single(fb) => std::slice::from_mut(fb),
            Self::DoubleBuffered { bufs, .. } => bufs,
        }
    }

    fn front_slot(&self) -> usize {
        match self {
            Self::Single(_) => 0,
            Self::DoubleBuffered { front_idx, .. } => *front_idx,
        }
    }

    fn back_slot(&self) -> usize {
        match self {
            Self::Single(_) => 0,
            Self::DoubleBuffered { front_idx, .. } => *front_idx ^ 1,
        }
    }

    pub fn front(&self) -> FbTarget {
        match *self {
            Self::Single(fb) => fb,
            Self::DoubleBuffered { bufs, .. } => bufs[self.front_slot()],
        }
    }

    pub fn back(&self) -> FbTarget {
        match *self {
            Self::Single(fb) => fb,
            Self::DoubleBuffered { bufs, .. } => bufs[self.back_slot()],
        }
    }
}

struct IntelTex {
    w: u32,
    h: u32,
    format: u32,
    intel_format: TexFormat,
    bpp: u32,
    stride: u32,
    buf: GpuBuf,
}

impl IntelTex {
    fn as_render_target(&self) -> RenderTarget {
        RenderTarget {
            gpu_va: self.buf.pa,
            width: self.w,
            height: self.h,
            stride_bytes: self.stride,
            format: if self.format == format::BGRA8 {
                ColorTargetFormat::Bgra8888Linear
            } else {
                ColorTargetFormat::Rgba8888Linear
            },
        }
    }
}

struct IntelBuf {
    size: u64,
    buf: Option<GpuBuf>,
    cpu: Option<Vec<u8>>,
}

struct IntelPipe {
    bin: IntelDrawBinary,
    copies: Vec<BankCopy>,
    vs_buf: GpuBuf,
    ps_buf: GpuBuf,
    vs_stage: IntelStageCode,
    ps_stage: IntelStageCode,
    varying_count: u8,
    varying_flat_mask: u32,
    blend_flags: u32,
    samplers: Vec<SamplerState>,
}

/// One pass on its way to the hardware: its draws and the descriptors they name by range. The
/// storage stays from pass to pass, so a draw allocates nothing.
#[derive(Default)]
struct PassScratch {
    draws: Vec<PreparedDraw>,
    vertex_bufs: Vec<VertexBufferDesc>,
    textures: Vec<RenderSurfaceState>,
    samplers: Vec<SamplerState>,
    /// Of the draw being prepared.
    bank: Vec<u8>,
    tex_sizes: Vec<[f32; 2]>,
}

impl PassScratch {
    fn clear(&mut self) {
        self.draws.clear();
        self.vertex_bufs.clear();
        self.textures.clear();
        self.samplers.clear();
    }
}

struct PreparedDraw {
    vs_stage: IntelStageCode,
    ps_stage: IntelStageCode,
    vertex_count: u32,
    instance_count: u32,
    draw_start: u32,
    index_buf: Option<(u64, IndexType, u32)>,
    vertex_bufs: Range<usize>,
    cbuf_slice: Option<(usize, usize)>,
    textures: Range<usize>,
    samplers: Range<usize>,
    varying_count: u8,
    varying_flat_mask: u32,
    blend: BlendMode,
    viewport: Viewport,
}

#[derive(Default)]
struct PointerState {
    x: f64,
    y: f64,
    buttons: u32,
    dirty: bool,
}

/// The scanout as the desktop's display menu sees it: one output in the mode it was found in,
/// keyed for saved profiles by its bus token.
struct ScanoutDisplays {
    snapshot: LinuxDisplaySnapshot,
    /// Desktop windows to tell, and requests to answer: (session, request, tag, refusal).
    untold: Vec<(u32, Id)>,
    answers: Vec<(u32, u64, u32, Option<String>)>,
    /// Why a mode other than the shown one is refused.
    no_modeset: &'static str,
}

impl ScanoutDisplays {
    /// `refresh_hz` 0.0: not known, so no mode is listed.
    fn new(name: &str, bus: Option<String>, (width, height, refresh_hz): (u32, u32, f64), no_modeset: &'static str) -> Self {
        let output = LinuxDisplayOutput {
            name: name.into(), width, height, refresh_hz, active: true, status: "active".into(),
            fingerprint: u64::from(width) << 32 | u64::from(height),
            modes: normalize_modes([(width, height, refresh_hz)]), pci: bus, ..Default::default()
        };
        Self { snapshot: single_screen_snapshot(vec![output], None), untold: Vec::new(), answers: Vec::new(), no_modeset }
    }

    /// The window system's part of `cmd`: a desktop window is told the inventory once the
    /// batch is done, a display request is answered then. `false`: the executor handles it.
    fn os(&mut self, sid: u32, cmd: &exec::OsCmd) -> bool {
        match cmd {
            exec::OsCmd::WindowCreate { id, kind, parent, .. }
                if sid != HOST && parent.is_none() && matches!(kind & 0xff, window_kind::NORMAL | window_kind::CHROMELESS) =>
            {
                self.untold.push((sid, *id));
                false
            }
            #[cfg(target_os = "linux")]
            exec::OsCmd::DirectDisplay { req, command } => {
                self.answers.push((sid, *req, u32::from(command.tag()), self.refusal(command)));
                true
            }
            _ => false,
        }
    }

    /// Why `command` cannot be done; `None` when it asks for what is shown already.
    #[cfg(target_os = "linux")]
    fn refusal(&self, command: &DisplayCommand) -> Option<String> {
        let output = &self.snapshot.outputs[0];
        let shown = |mode: &str| parse_mode_string(mode).is_some_and(|(w, h, hz)| {
            (w, h) == (output.width, output.height) && (hz.is_none() || match_mode_rate(&output.modes, w, h, hz).is_some())
        });
        match command {
            DisplayCommand::Mode { name, mode } if *name == output.name => (!mode.as_deref().is_none_or(shown)).then(|| self.no_modeset.into()),
            DisplayCommand::Source(name) if *name == output.name => None,
            DisplayCommand::Pacing(DisplayPacing::Auto) | DisplayCommand::Virtual(None) => None,
            DisplayCommand::Mode { name, .. } | DisplayCommand::Source(name) => Some(format!("there is no output {name}")),
            _ => Some(format!("{} is the only output, in one mode", output.name)),
        }
    }

    /// Delivers what `os` took: the inventory to each new desktop window of a root session,
    /// and the answers.
    fn flush(&mut self, world: &mut World) {
        for (sid, window) in self.untold.drain(..) {
            let Some(s) = world.session_mut(sid).filter(|s| s.parent == HOST) else { continue };
            let inventory = self.snapshot.pack(f64::from(s.dpi));
            s.events.direct_displays(window, 1, &inventory);
        }
        for (sid, req, tag, refusal) in self.answers.drain(..) {
            if let Some(s) = world.session_mut(sid) {
                s.events.direct_display_result(req, tag, refusal.is_none(), refusal.unwrap_or_default().as_bytes());
            }
        }
    }
}

/// Real hardware Intel Gen12 / Xe-LP / Xe-HPG / Xe-LPG / Xe2 `makepad_hal::Backend` + `exec::Gpu`.
pub struct IntelBackend<M: Mmio + Send, G: Mmio + Send, A: GpuAlloc + Send, C: Clock + Send, I: InputPoller> {
    pub(crate) dev: IntelDevice<M, G, A>,
    pub(crate) clock: C,
    input: I,
    scanout: ScanoutMode,
    dummy_tex: IntelTex,
    cbuf_arena: GpuBuf,
    scratch: PassScratch,
    mmu_dirty: bool,
    retired: Vec<GpuBuf>,
    textures: FastMap<(u32, Id), IntelTex>,
    buffers: FastMap<(u32, Id), IntelBuf>,
    pipelines: FastMap<(u32, Id), IntelPipe>,
    pointer: PointerState,
    windows: DisplayWindows,
    pub(crate) shader_dialect: u32,
    /// None services pending flips. Some arms a finished backbuffer.
    pub(crate) present: Option<Box<dyn FnMut(u64, Option<FbTarget>) -> (bool, Option<u64>) + Send>>,
    pending_flip: bool,
    local_flips: u64,
    displays: ScanoutDisplays,
    /// A submission hung and the sessions do not know yet.
    hung: bool,
    /// When the lost GPU is reset. Until then nothing is submitted.
    resets: Backoff,
    #[cfg(feature = "gpu-pci")]
    _standalone: Option<crate::gpu_registry::HostDriver>,
}

pub type LiveIntelBackend =
    IntelBackend<PalPciBarMmio, PalPciBarMmio, PalIntelAlloc, PalClock, PalInput>;

// Use the reclaimable GGTT range allocator for owned framebuffers. A contiguous
// scanout may span a non-power-of-two number of pages.
fn map_scanout<M: Mmio, G: Mmio, A: GpuAlloc>(
    dev: &mut IntelDevice<M, G, A>, buf: GpuBuf,
) -> Result<u32, makepad_os_intel::IntelError> {
    let mut chunks = Vec::new();
    let mut left = buf.len.next_multiple_of(PAGE_SIZE);
    let mut bus = buf.pa;
    while left != 0 {
        let len = 1 << left.ilog2();
        chunks.push(makepad_os_intel::ExternalChunk { bus, len });
        bus += len as u64;
        left -= len;
    }
    dev.map_scanout_chunks(&chunks, true)
}

impl LiveIntelBackend {
    /// Initialize Intel GPU hardware over `KernelPalTable` PCIe BAR0 (`GTTMMADR`: lower half MMIO,
    /// upper half 64-bit GGTT PTEs), optional BAR2 (`GMADR`/`LMEM` WC), and coherent DMA.
    pub fn open_live(pal: &'static KernelPalTable) -> Result<Self, String> {
        let (index, desc, _) = find_intel_gpu(pal)
            .ok_or_else(|| "no Intel PCI display controller (0x8086) found".to_string())?;

        Self::open_live_at(pal, index, desc)
    }

    pub fn open_live_at(pal: &'static KernelPalTable, index: u32, desc: PciDeviceDesc) -> Result<Self, String> {
        #[cfg(feature = "gpu-pci")]
        {
            let mut owner = crate::gpu_registry::GpuRegistry::driver_for(pal, index, &desc)?;
            let mut backend = Self::open_claimed(pal, index, desc, &mut owner)?;
            backend._standalone = Some(owner);
            Ok(backend)
        }
        #[cfg(not(feature = "gpu-pci"))]
        Self::open_claimed(pal, index, desc)
    }

    /// Composite ownership moves to the power worker before the device can park.
    pub(crate) fn open_claimed(pal: &'static KernelPalTable, index: u32, desc: PciDeviceDesc,
        #[cfg(feature = "gpu-pci")] owner: &mut crate::gpu_registry::HostDriver) -> Result<Self, String>
    {
        let mut current = PciDeviceDesc::default();
        if desc.vendor_id != PCI_VENDOR_INTEL || desc.class != PCI_CLASS_DISPLAY
            || (pal.pci_device_info)(index, &mut current) != 0 || current != desc
        {
            return Err("Intel PCI display controller changed".into());
        }

        #[cfg(feature = "gpu-pci")]
        owner.activate(index)?;
        let mut command = 0;
        if (pal.pci_config_read32)(index, PCI_COMMAND, &mut command) != 0 || command == u32::MAX
            || (pal.pci_config_write32)(index, PCI_COMMAND,
                (command & 0xffff) | u32::from(PCI_CMD_MEM_SPACE | PCI_CMD_BUS_MASTER)) != 0
        {
            return Err("cannot enable Intel PCI memory and DMA".into());
        }

        let map_bar = |bar: u8, wc: u32| -> Result<(u64, u64), String> {
            let (mut va, mut size) = (0u64, 0u64);
            let rc = (pal.pci_map_bar)(index, bar, wc, &mut va, &mut size);
            if rc < 0 || va == 0 || size == 0 {
                return Err(format!("Intel PCI BAR{bar} map failed (rc={rc})"));
            }
            Ok((va, size))
        };

        // BAR0 (`GTTMMADR`): uncached mapping split evenly into lower MMIO + upper GGTT PTEs.
        let (bar0_va, bar0_size) = map_bar(0, 0)?;
        if bar0_size < (2 << 20) {
            return Err(format!("Intel BAR0 GTTMMADR too small ({bar0_size:#x})"));
        }
        let half = bar0_size / 2;
        // BAR2 (`GMADR` / discrete `LMEM`): optional write-combining window.
        let (lmem_va, lmem_size) = map_bar(2, 1).unwrap_or((0, 0));

        let mmio = PalPciBarMmio::new(bar0_va, half);
        let ggtt_mmio = PalPciBarMmio::new(bar0_va + half, half);
        let clock = PalClock::new(pal);
        let alloc = PalIntelAlloc::new(pal, lmem_va, lmem_size);

        let mut dev = IntelDevice::init(mmio, ggtt_mmio, half, &clock, alloc, desc.device_id)
            .map_err(|e| format!("Intel GPU {:04x}:{:04x} init failed: {e:?}", desc.vendor_id, desc.device_id))?;

        // Safe UEFI GOP handoff: preserve active pipe/plane. Upgrade to double-buffered `PLANE_SURF`
        // flipping only when active `PLANE_SURF_1` translates in GGTT to `pal.fb.phys_base`.
        let gop_ggtt = dev.display.as_ref().and_then(|d| {
            let off = d.state.primary_ggtt_offset;
            (dev.ggtt.translate(&dev.ggtt_mmio, off)? == pal.fb.phys_base).then_some(off)
        });
        let owns_gop = gop_ggtt.is_some()
            || desc.bars.iter().any(|bar| bar.phys != 0 && bar.flags &
                (makepad_os_core::abi::pci::PCI_BAR_UNASSIGNED | makepad_os_core::abi::pci::PCI_BAR_IO) == 0
                && pal.fb.phys_base.wrapping_sub(bar.phys) < bar.size);
        let scanout = if owns_gop && pal.fb.present != 0 && pal.fb.phys_base != 0 && pal.fb_va != 0 {
            let width = pal.fb.width.max(1);
            let height = pal.fb.height.max(1);
            let stride_bytes = pal.fb.stride_pixels.max(width) * 4;
            let len = (stride_bytes as usize) * (height as usize);
            let format = match PixelFormat::from_u32(pal.fb.format) {
                PixelFormat::Rgbx8888 => ColorTargetFormat::Rgba8888Linear,
                _ => ColorTargetFormat::Bgra8888Linear,
            };
            let gop_fb = FbTarget {
                buf: GpuBuf { va: pal.fb_va, pa: pal.fb.phys_base, len },
                ggtt_offset: gop_ggtt,
                width,
                height,
                stride_bytes,
                format,
                owned: false,
            };
            if gop_ggtt.is_some() {
                if let Some(back_buf) = dev.alloc.alloc_gpu(len, PAGE_SIZE) {
                    if let Ok(back_ggtt) = map_scanout(&mut dev, back_buf) {
                        let back_fb = FbTarget {
                            buf: back_buf,
                            ggtt_offset: Some(back_ggtt),
                            width,
                            height,
                            stride_bytes,
                            format,
                            owned: true,
                        };
                        ScanoutMode::DoubleBuffered {
                            bufs: [gop_fb, back_fb],
                            front_idx: 0,
                            wait_vsync: true,
                        }
                    } else {
                        dev.alloc.free_gpu(back_buf);
                        ScanoutMode::Single(gop_fb)
                    }
                } else {
                    ScanoutMode::Single(gop_fb)
                }
            } else {
                ScanoutMode::Single(gop_fb)
            }
        } else {
            let (width, height) = dev
                .display
                .as_ref()
                .map(|d| (d.state.width.max(64), d.state.height.max(64)))
                .unwrap_or((1280, 720));
            let min_stride = (width * 4).next_multiple_of(64);
            let stride_bytes = dev.display.as_ref().map_or(min_stride, |d| d.state.stride_bytes.max(min_stride));
            let len = (stride_bytes as usize) * (height as usize);
            let buf_a = dev
                .alloc
                .alloc_gpu(len, PAGE_SIZE)
                .ok_or("failed to allocate Intel primary framebuffer")?;
            let ggtt_a = map_scanout(&mut dev, buf_a).ok();
            let fb_a = FbTarget {
                buf: buf_a,
                ggtt_offset: ggtt_a,
                width,
                height,
                stride_bytes,
                format: if dev.display.as_ref().is_some_and(|d| d.state.is_rgbx) {
                    ColorTargetFormat::Rgba8888Linear
                } else { ColorTargetFormat::Bgra8888Linear },
                owned: true,
            };
            if dev.display.is_some() && ggtt_a.is_some() {
                if let Some(buf_b) = dev.alloc.alloc_gpu(len, PAGE_SIZE) {
                    if let Ok(ggtt_b) = map_scanout(&mut dev, buf_b) {
                        let fb_b = FbTarget { buf: buf_b, ggtt_offset: Some(ggtt_b), ..fb_a };
                        ScanoutMode::DoubleBuffered {
                            bufs: [fb_a, fb_b],
                            front_idx: 0,
                            wait_vsync: true,
                        }
                    } else {
                        dev.alloc.free_gpu(buf_b);
                        ScanoutMode::Single(fb_a)
                    }
                } else {
                    ScanoutMode::Single(fb_a)
                }
            } else {
                ScanoutMode::Single(fb_a)
            }
        };

        let backend = Self::from_device_with_scanout(dev, clock, PalInput::new(pal), scanout)?;
        let a = desc.addr;
        Ok(backend.on_bus(format!("{:04x}:{:02x}:{:02x}.{:x}", a.segment, a.bus, a.dev, a.func)))
    }

    /// Register `LiveIntelBackend` under `backend_id::INTEL` on `hal` if an Intel PCI GPU is present.
    /// Returns the detected [`IntelArch`] when registered so the caller can bind `dialect::INTEL_XE`.
    pub fn register_if_present(hal: &Hal, pal: &'static KernelPalTable) -> Option<IntelArch> {
        let (_, desc, arch) = find_intel_gpu(pal)?;
        println!(
            "[hal-intel] registering Intel GPU {:04x}:{:04x} (arch={arch:?}) on backend_id::INTEL",
            desc.vendor_id, desc.device_id
        );
        hal.register_backend(
            backend_id::INTEL,
            Box::new(move |_ctx: &BackendCtx| {
                let backend = LiveIntelBackend::open_live(pal)?;
                Ok(Box::new(backend) as Box<dyn Backend>)
            }),
        );
        Some(arch)
    }
}

impl<M: Mmio + Send, G: Mmio + Send, A: GpuAlloc + Send, C: Clock + Send, I: InputPoller>
    IntelBackend<M, G, A, C, I>
{
    /// Construct an `IntelBackend` around an already-initialized `IntelDevice` and single framebuffer.
    #[allow(dead_code)]
    pub fn from_device(
        dev: IntelDevice<M, G, A>,
        clock: C,
        input: I,
        fb: FbTarget,
    ) -> Result<Self, String> {
        Self::from_device_with_scanout(dev, clock, input, ScanoutMode::Single(fb))
    }

    /// Construct an `IntelBackend` with explicit double-buffered Intel Display scanout buffers.
    #[allow(dead_code)]
    pub fn from_device_double_buffered(
        dev: IntelDevice<M, G, A>,
        clock: C,
        input: I,
        front: FbTarget,
        back: FbTarget,
        wait_vsync: bool,
    ) -> Result<Self, String> {
        Self::from_device_with_scanout(
            dev,
            clock,
            input,
            ScanoutMode::DoubleBuffered { bufs: [front, back], front_idx: 0, wait_vsync },
        )
    }

    /// Construct an `IntelBackend` around an initialized `IntelDevice` and [`ScanoutMode`].
    pub fn from_device_with_scanout(
        mut dev: IntelDevice<M, G, A>,
        clock: C,
        input: I,
        mut scanout: ScanoutMode,
    ) -> Result<Self, String> {
        let dummy = dev.alloc.alloc_gpu(PAGE_SIZE, PAGE_SIZE);
        let arena = dummy.and_then(|_| dev.alloc.alloc_gpu(CBUF_ARENA_INIT, PAGE_SIZE));
        let (Some(dummy_buf), Some(cbuf_arena)) = (dummy, arena) else {
            if let Some(buf) = dummy { dev.alloc.free_gpu(buf) }
            for fb in scanout.targets_mut().iter().filter(|fb| fb.owned) {
                if fb.ggtt_offset.is_none_or(|off| dev.unmap_scanout_chunks(off, fb.buf.len.next_multiple_of(PAGE_SIZE)).is_ok()) {
                    dev.alloc.free_gpu(fb.buf);
                }
            }
            return Err("Intel dummy texture or uniform arena OOM".into());
        };
        let dummy_tex = IntelTex {
            w: 1,
            h: 1,
            format: format::RGBA8,
            intel_format: TexFormat::Rgba8Unorm,
            bpp: 4,
            stride: 64,
            buf: dummy_buf,
        };

        // Acquire ownership first. Any failed page-table setup takes the same
        // invalidation path as a normal close, including a partially mapped buffer.
        let mut backend = Self {
            dev,
            clock,
            input,
            scanout,
            dummy_tex,
            cbuf_arena,
            scratch: PassScratch::default(),
            mmu_dirty: true,
            retired: Vec::new(),
            textures: FastMap::default(),
            buffers: FastMap::default(),
            pipelines: FastMap::default(),
            pointer: PointerState::default(),
            windows: DisplayWindows::default(),
            shader_dialect: dialect::INTEL_XE,
            #[cfg(feature = "gpu-pci")]
            _standalone: None,
            present: None,
            pending_flip: false,
            local_flips: 0,
            displays: ScanoutDisplays::new("GOP-1", None, (scanout.front().width, scanout.front().height, DISPLAY_HZ), NO_MODESET),
            hung: false,
            resets: Backoff::new(RESET_NS, RESET_CALM_NS, u32::MAX),
        };
        let dev = &mut backend.dev;
        let double = matches!(backend.scanout, ScanoutMode::DoubleBuffered { .. });
        for fb in backend.scanout.targets_mut() {
            dev.ppgtt.map_buf_identity(&mut dev.alloc, &fb.buf, PteFlags::DMA_RW_WC)
                .map_err(|e| format!("Intel PPGTT map scanout buffer failed: {e:?}"))?;
            if fb.ggtt_offset.is_none() && fb.owned {
                match map_scanout(dev, fb.buf) {
                    Ok(offset) => fb.ggtt_offset = Some(offset),
                    Err(e) if double => return Err(format!("Intel GGTT map scanout failed: {e:?}")),
                    Err(_) => {}
                }
            }
        }
        for buf in [dummy_buf, cbuf_arena] {
            dev.ppgtt.map_buf_identity(&mut dev.alloc, &buf, PteFlags::DMA_RO)
                .map_err(|e| format!("Intel PPGTT map failed: {e:?}"))?;
        }
        backend.flush_mmu_if_dirty().map_err(|e| format!("Intel PPGTT TLB flush failed: {e:?}"))?;
        Ok(backend)
    }

    #[allow(dead_code)]
    pub fn device(&self) -> &IntelDevice<M, G, A> {
        &self.dev
    }

    #[allow(dead_code)]
    pub fn flip_count(&self) -> u64 {
        self.local_flips
    }

    #[allow(dead_code)]
    /// The PCI address saved display profiles find this GPU's output by.
    fn on_bus(mut self, bus: String) -> Self {
        self.displays.snapshot.outputs[0].pci = Some(bus);
        self
    }

    pub fn current_front_pa(&self) -> u64 {
        self.scanout.front().buf.pa
    }

    pub fn owns_gop(&self) -> bool {
        !self.scanout.front().owned || !self.scanout.back().owned
    }

    pub fn engines_idle(&self) -> bool {
        let dev = &self.dev;
        dev.rcs.is_idle(&dev.alloc) && dev.bcs.is_idle(&dev.alloc)
            && dev.ccs.as_ref().is_none_or(|ccs| ccs.is_idle(&dev.alloc))
    }

    fn is_lost(&self) -> bool {
        self.hung || self.resets.due().is_some()
    }

    /// Tells the sessions about a hang that was just found.
    fn report_hang(&mut self, world: &mut World) {
        if core::mem::take(&mut self.hung) {
            self.resets.stopped(world.now());
            eprintln!("[hal-intel] the GPU hangs: reset {} is planned", self.resets.tries() + 1);
            exec::device_lost(world);
        }
    }

    /// Resets a lost GPU once that is due.
    fn recover(&mut self, world: &mut World) {
        self.report_hang(world);
        if !self.resets.is_due(world.now()) {
            return;
        }
        self.resets.begin();
        if exec::device_reset(self, world) {
            self.resets.started(world.now());
            eprintln!("[hal-intel] the GPU runs again");
        } else {
            self.resets.failed(world.now());
        }
    }

    fn flush_mmu_if_dirty(&mut self) -> Result<(), makepad_os_intel::IntelError> {
        let retiring = !self.retired.is_empty() && self.engines_idle();
        let dev = &mut self.dev;
        if retiring {
            self.mmu_dirty = true;
            for buf in &self.retired {
                for off in (0..buf.len).step_by(PAGE_SIZE) {
                    dev.ppgtt.unmap_4k(&mut dev.alloc, buf.pa + off as u64)?;
                }
            }
        }
        if self.mmu_dirty {
            dev.ppgtt.flush_tlb(&dev.mmio, &self.clock, dev.profile.gen)?;
            self.mmu_dirty = false;
        }
        if retiring {
            for buf in self.retired.drain(..) { dev.alloc.free_gpu(buf) }
        }
        Ok(())
    }

    /// Retires the objects of `session`, or of all of them, for one invalidation.
    fn retire_objects(&mut self, session: Option<u32>) {
        let retiring = |sid: u32| session.is_none_or(|s| s == sid);
        for (_, tex) in self.textures.extract_if(|(sid, _), _| retiring(*sid)) {
            self.retired.push(tex.buf);
        }
        for (_, buf) in self.buffers.extract_if(|(sid, _), _| retiring(*sid)) {
            self.retired.extend(buf.buf);
        }
        for (_, pipe) in self.pipelines.extract_if(|(sid, _), _| retiring(*sid)) {
            self.retired.extend([pipe.vs_buf, pipe.ps_buf]);
        }
    }

    /// Releases a session's objects, or on drop everything the backend has.
    fn release_resources(&mut self, session: Option<u32>) {
        self.retire_objects(session);
        if session.is_none() {
            self.retired.extend([self.dummy_tex.buf, self.cbuf_arena]);
            for fb in self.scanout.targets_mut().iter().filter(|fb| fb.owned) {
                if let Some(offset) = fb.ggtt_offset {
                    let bytes = fb.buf.len.next_multiple_of(PAGE_SIZE);
                    if let Err(e) = self.dev.unmap_scanout_chunks(offset, bytes) {
                        eprintln!("[hal-intel] retaining scanned or unflushed GGTT buffer: {e:?}");
                        continue;
                    }
                }
                self.retired.push(fb.buf);
            }
        }
        if let Err(e) = self.flush_mmu_if_dirty() {
            eprintln!("[hal-intel] retaining DMA pending PPGTT invalidation: {e:?}");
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
            .ok_or("Intel uniform arena resize OOM")?;
        if let Err(e) = self.dev.ppgtt.map_buf_identity(&mut self.dev.alloc, &new_buf, PteFlags::DMA_RO) {
            self.retired.push(new_buf);
            return Err(format!("Intel uniform arena PPGTT map failed: {e:?}"));
        }
        if self.cbuf_arena.len > 0 {
            let mut prev = vec![0u8; self.cbuf_arena.len];
            self.dev.alloc.read_buf(&self.cbuf_arena, 0, &mut prev);
            self.dev.alloc.write_buf(&new_buf, 0, &prev);
        }
        let old = core::mem::replace(&mut self.cbuf_arena, new_buf);
        self.retired.push(old);
        self.mmu_dirty = true;
        Ok(())
    }

    fn service_display(&mut self) -> bool {
        let Some(present) = self.present.as_mut() else { return true };
        let (ready, latched) = present(self.clock.now_ns(), None);
        if ready && self.pending_flip {
            if let ScanoutMode::DoubleBuffered { bufs, front_idx, .. } = &mut self.scanout {
                let fb = bufs[*front_idx ^ 1];
                if latched == fb.ggtt_offset.map(u64::from) { *front_idx ^= 1 }
            }
            self.pending_flip = false;
        }
        ready
    }

    fn present_window_frame(&mut self) {
        if let Some(present) = self.present.as_mut() {
            if present(self.clock.now_ns(), Some(self.scanout.back())).0 {
                self.pending_flip = true;
                self.local_flips += 1;
                FLIPS_SUBMITTED.fetch_add(1, Ordering::Relaxed);
            }
            return;
        }
        match &mut self.scanout {
            ScanoutMode::DoubleBuffered { bufs, front_idx, wait_vsync } => {
                let back_idx = *front_idx ^ 1;
                if self.dev.display.is_some() {
                    if let Some(back_ggtt) = bufs[back_idx].ggtt_offset {
                        match self.dev.flip_scanout(&self.clock, back_ggtt, *wait_vsync) {
                            Ok(_) => {
                                *front_idx = back_idx;
                                self.local_flips += 1;
                                FLIPS_SUBMITTED.fetch_add(1, Ordering::Relaxed);
                            }
                            Err(e) => {
                                SUBMIT_ERRORS.fetch_add(1, Ordering::Relaxed);
                                eprintln!("[hal-intel] Display PLANE_SURF flip error: {e:?}");
                            }
                        }
                    } else {
                        *front_idx = back_idx;
                        self.local_flips += 1;
                        FLIPS_SUBMITTED.fetch_add(1, Ordering::Relaxed);
                    }
                } else {
                    *front_idx = back_idx;
                    self.local_flips += 1;
                    FLIPS_SUBMITTED.fetch_add(1, Ordering::Relaxed);
                }
            }
            ScanoutMode::Single(fb) => {
                if self.dev.display.is_some() {
                    if let Some(ggtt_off) = fb.ggtt_offset {
                        if self.dev.flip_scanout(&self.clock, ggtt_off, false).is_ok() {
                            self.local_flips += 1;
                            FLIPS_SUBMITTED.fetch_add(1, Ordering::Relaxed);
                        }
                    }
                }
            }
        }
    }

    fn read_window(&mut self, s: &Session, window: Option<Id>) -> Option<Pixels> {
        if hal_pci_window::direct(s) {
            self.service_display();
        }
        let (buf, rt) = match self.windows.source(s, window, self.scanout.front_slot())? {
            Surface::Scanout => {
                let fb = self.scanout.front();
                (fb.buf, fb.as_render_target())
            }
            Surface::Texture(id) => {
                let tex = self.textures.get(&(s.id, id))?;
                (tex.buf, tex.as_render_target())
            }
        };
        let channels = match rt.format {
            ColorTargetFormat::Rgba8888Linear => Channels::Rgba,
            ColorTargetFormat::Bgra8888Linear => Channels::Bgra,
            ColorTargetFormat::Xrgb8888Linear => Channels::Xrgb,
        };
        hal_pci_window::pixels(rt.width, rt.height, rt.stride_bytes, channels, buf.len,
            |off, row| self.dev.alloc.read_buf(&buf, off, row))
    }

    fn drain_input(&mut self, world: &mut World, sid: u32) {
        let mut evs = [VirtioInputEvent::default(); 64];
        let count = self.input.poll_events(&mut evs);
        if count == 0 {
            return;
        }
        let target_sid = self.windows.active.unwrap_or(sid);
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

        let fb = self.scanout.front();
        let max_x = f64::from(fb.width.saturating_sub(1));
        let max_y = f64::from(fb.height.saturating_sub(1));
        let now = self.clock.now_ns();
        s.events.set_time(now);

        const REL_X: u16 = 0;
        const REL_Y: u16 = 1;
        const ABS_X: u16 = 0;
        const ABS_Y: u16 = 1;
        const BTN_LEFT: u16 = 0x110;
        const BTN_RIGHT: u16 = 0x111;
        const BTN_MIDDLE: u16 = 0x112;
        const SYN_REPORT: u16 = 0;

        for ev in &evs[..count] {
            match ev.event_type {
                EV_REL => match ev.code {
                    REL_X => {
                        self.pointer.x = (self.pointer.x + f64::from(ev.value)).clamp(0.0, max_x);
                        self.pointer.dirty = true;
                    }
                    REL_Y => {
                        self.pointer.y = (self.pointer.y + f64::from(ev.value)).clamp(0.0, max_y);
                        self.pointer.dirty = true;
                    }
                    _ => {}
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
                    let btn = match ev.code {
                        BTN_LEFT => Some(0u32),
                        BTN_RIGHT => Some(1u32),
                        BTN_MIDDLE => Some(2u32),
                        _ => None,
                    };
                    if let Some(b) = btn {
                        let down = ev.value != 0;
                        if down {
                            self.pointer.buttons |= 1 << b;
                            s.events.mouse_down(win, self.pointer.x, self.pointer.y, b, 0);
                        } else {
                            self.pointer.buttons &= !(1 << b);
                            s.events.mouse_up(win, self.pointer.x, self.pointer.y, b, 0);
                        }
                    }
                }
                EV_SYN if ev.code == SYN_REPORT => {
                    if self.pointer.dirty {
                        s.events.mouse_move(win, self.pointer.x, self.pointer.y, 0.0, 0.0, 0);
                        self.pointer.dirty = false;
                    }
                }
                _ => {}
            }
        }
    }
}

impl<M: Mmio + Send, G: Mmio + Send, A: GpuAlloc + Send, C: Clock + Send, I: InputPoller> exec::DeviceReset
    for IntelBackend<M, G, A, C, I>
{
    /// Submissions complete inline, so the hung GPU owes no event. The scanout stays as it is.
    fn replace_device(&mut self, _world: &mut World) -> Result<(), String> {
        self.dev.reset_engines(&self.clock).map_err(|e| format!("Intel engine reset failed: {e:?}"))?;
        self.retire_objects(None);
        self.flush_mmu_if_dirty().map_err(|e| format!("Intel PPGTT TLB flush failed: {e:?}"))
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

impl<M: Mmio + Send, G: Mmio + Send, A: GpuAlloc + Send, C: Clock + Send, I: InputPoller> Drop
    for IntelBackend<M, G, A, C, I>
{
    fn drop(&mut self) {
        self.release_resources(None);
        if !self.retired.is_empty() {
            eprintln!("[hal-intel] retaining {} busy DMA buffers", self.retired.len());
        }
    }
}

fn map_hal_format(fmt: u32) -> Option<(TexFormat, u32)> {
    match fmt {
        format::RGBA8 => Some((TexFormat::Rgba8Unorm, 4)),
        format::BGRA8 => Some((TexFormat::Bgra8Unorm, 4)),
        format::R8 => Some((TexFormat::R8Unorm, 1)),
        format::RG8 => Some((TexFormat::Rg8Unorm, 2)),
        format::RGBA32F => Some((TexFormat::Rgba32F, 16)),
        format::R32F => Some((TexFormat::R32F, 4)),
        format::R32UINT => Some((TexFormat::R32Uint, 4)),
        _ => None,
    }
}

fn build_viewport(pass_vp: [f32; 4], scissor: [f32; 4], rt_w: u32, rt_h: u32) -> Option<Viewport> {
    let (vx, vy, vw, vh) = if pass_vp[2] > 0.0 && pass_vp[3] > 0.0 {
        (pass_vp[0], pass_vp[1], pass_vp[2], pass_vp[3])
    } else {
        (0.0, 0.0, rt_w as f32, rt_h as f32)
    };
    let clip_minx = vx.max(0.0);
    let clip_miny = vy.max(0.0);
    let clip_maxx = (vx + vw).min(rt_w as f32);
    let clip_maxy = (vy + vh).min(rt_h as f32);
    if clip_maxx <= clip_minx || clip_maxy <= clip_miny {
        return None;
    }

    let mut s_min_x = (clip_minx.floor() as u32).min(rt_w.saturating_sub(1)) as u16;
    let mut s_min_y = (clip_miny.floor() as u32).min(rt_h.saturating_sub(1)) as u16;
    let mut s_max_x = (clip_maxx.ceil() as u32).min(rt_w) as u16;
    let mut s_max_y = (clip_maxy.ceil() as u32).min(rt_h) as u16;

    if scissor.iter().all(|v| v.is_finite()) {
        let sx0 = scissor[0].max(0.0).floor() as u32;
        let sy0 = scissor[1].max(0.0).floor() as u32;
        let sx1 = (scissor[0] + scissor[2]).max(0.0).ceil() as u32;
        let sy1 = (scissor[1] + scissor[3]).max(0.0).ceil() as u32;
        if sx1 <= sx0 || sy1 <= sy0 || sx0 >= rt_w || sy0 >= rt_h {
            return None;
        }
        s_min_x = s_min_x.max(sx0.min(rt_w) as u16);
        s_min_y = s_min_y.max(sy0.min(rt_h) as u16);
        s_max_x = s_max_x.min(sx1.min(rt_w) as u16);
        s_max_y = s_max_y.min(sy1.min(rt_h) as u16);
        if s_min_x >= s_max_x || s_min_y >= s_max_y {
            return None;
        }
    }

    Some(Viewport {
        x: clip_minx,
        y: clip_miny,
        width: clip_maxx - clip_minx,
        height: clip_maxy - clip_miny,
        min_z: 0.0,
        max_z: 1.0,
        scissor_min_x: s_min_x,
        scissor_min_y: s_min_y,
        scissor_max_x: s_max_x,
        scissor_max_y: s_max_y,
    })
}

impl<M: Mmio + Send, G: Mmio + Send, A: GpuAlloc + Send, C: Clock + Send, I: InputPoller> Gpu
    for IntelBackend<M, G, A, C, I>
{
    fn texture_create(&mut self, s: &mut Session, id: Id, t: &mut TextureObj) -> Result<(), String> {
        let Some((intel_format, bpp)) = map_hal_format(t.format) else {
            return Err(format!("IntelBackend: unsupported texture format {}", format::name(t.format)));
        };
        let w = t.w.max(1);
        let h = t.h.max(1);
        if w > 16384 || h > 16384 {
            return Err(format!("IntelBackend: texture {w}x{h} exceeds 16384 limit"));
        }
        let stride = (w * bpp).next_multiple_of(64);
        let alloc_bytes = ((stride as usize) * (h as usize)).max(PAGE_SIZE);
        let buf = self
            .dev
            .alloc
            .alloc_gpu(alloc_bytes, PAGE_SIZE)
            .ok_or("IntelBackend: texture DMA allocation failed")?;
        if let Err(e) = self
            .dev
            .ppgtt
            .map_buf_identity(&mut self.dev.alloc, &buf, PteFlags::DMA_RW)
        {
            self.retired.push(buf);
            return Err(format!("IntelBackend: texture PPGTT map failed: {e:?}"));
        }
        self.mmu_dirty = true;
        t.bytes = buf.len as u64;
        if let Some(old) = self.textures.insert(
            (s.id, id),
            IntelTex { w, h, format: t.format, intel_format, bpp, stride, buf },
        ) {
            self.retired.push(old.buf);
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
        if rw == 0 || rh == 0 || rx.checked_add(rw).is_none_or(|end| end > tex.w) || ry.checked_add(rh).is_none_or(|end| end > tex.h) {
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
            self.retired.push(tex.buf);
        }
    }

    fn texture_readback(&mut self, s: &mut Session, id: Id, req: u32, rect: [u32; 4]) {
        let Some(tex) = self.textures.get(&(s.id, id)) else {
            s.events.readback(req, readback::STALE, [0; 4], None);
            return;
        };
        let [rx, ry, rw, rh] = rect;
        if rw == 0 || rh == 0 || rx.checked_add(rw).is_none_or(|end| end > tex.w) || ry.checked_add(rh).is_none_or(|end| end > tex.h) {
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
        let handle = self.textures.get(&(s.id, id)).map_or(0, |t| t.buf.pa);
        s.events.texture_shared(id, handle);
    }

    fn texture_import(&mut self, _s: &mut Session, _id: Id, _handle: u64, _kind: u32) -> Option<TextureObj> {
        None
    }

    fn buffer_create(&mut self, s: &mut Session, id: Id, b: &mut BufferObj) -> Result<(), String> {
        let kind = b.kind & buffer_kind::KIND_MASK;
        let size = b.size;
        let entry = if kind == buffer_kind::UNIFORM {
            IntelBuf { size, buf: None, cpu: Some(vec![0u8; size as usize]) }
        } else {
            let alloc_len = (size as usize).max(PAGE_SIZE);
            let gpu_buf = self
                .dev
                .alloc
                .alloc_gpu(alloc_len, PAGE_SIZE)
                .ok_or("IntelBackend: buffer DMA allocation failed")?;
            let flags = if kind == buffer_kind::STORAGE {
                PteFlags::DMA_RW
            } else {
                PteFlags::DMA_RO
            };
            if let Err(e) = self.dev.ppgtt.map_buf_identity(&mut self.dev.alloc, &gpu_buf, flags) {
                self.retired.push(gpu_buf);
                return Err(format!("IntelBackend: buffer PPGTT map failed: {e:?}"));
            }
            self.mmu_dirty = true;
            b.bytes = gpu_buf.len as u64;
            IntelBuf { size, buf: Some(gpu_buf), cpu: None }
        };
        if let Some(old) = self.buffers.insert((s.id, id), entry) {
            if let Some(buf) = old.buf {
                self.retired.push(buf);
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
                self.retired.push(buf);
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
        if dialect != self.shader_dialect {
            return PipeStatus::Failed(format!("IntelBackend expects dialect::INTEL_XE, got {dialect}"));
        }
        let bin = match IntelDrawBinary::decode(blob.code) {
            Ok(b) => b,
            Err(e) => return PipeStatus::Failed(format!("MKPINT1 decode failed: {e}")),
        };
        if bin.arch != arch_for_gen(self.dev.profile.gen) {
            return PipeStatus::Failed("shader ISA does not match the session GPU".into());
        }
        let vs_len = bin.vertex.code_bytes.len().max(PAGE_SIZE);
        let ps_len = bin.fragment.code_bytes.len().max(PAGE_SIZE);
        let Some(vs_buf) = self.dev.alloc.alloc_gpu(vs_len, PAGE_SIZE) else {
            return PipeStatus::Failed("IntelBackend: vertex shader DMA OOM".into());
        };
        let Some(ps_buf) = self.dev.alloc.alloc_gpu(ps_len, PAGE_SIZE) else {
            self.dev.alloc.free_gpu(vs_buf);
            return PipeStatus::Failed("IntelBackend: fragment shader DMA OOM".into());
        };
        self.dev.alloc.write_buf(&vs_buf, 0, &bin.vertex.code_bytes);
        self.dev.alloc.write_buf(&ps_buf, 0, &bin.fragment.code_bytes);

        // GPU W^X: shader code pages are executable + readable, NEVER writable.
        if let Err(e) = self.dev.ppgtt.map_buf_identity(&mut self.dev.alloc, &vs_buf, PteFlags::SHADER_RX) {
            self.retired.push(vs_buf);
            self.retired.push(ps_buf);
            return PipeStatus::Failed(format!("IntelBackend: vertex shader PPGTT map failed: {e:?}"));
        }
        if let Err(e) = self.dev.ppgtt.map_buf_identity(&mut self.dev.alloc, &ps_buf, PteFlags::SHADER_RX) {
            self.retired.push(vs_buf);
            self.retired.push(ps_buf);
            return PipeStatus::Failed(format!("IntelBackend: fragment shader PPGTT map failed: {e:?}"));
        }
        self.mmu_dirty = true;

        let vs_stage = IntelStageCode {
            code_va: vs_buf.pa,
            simd_width: bin.vertex.simd_width,
            grf_count: bin.vertex.grf_count,
            dispatch_grf_start: bin.vertex.dispatch_grf_start,
            slm_bytes: 0,
            uses_discard: false,
            reads_fragcoord: false,
        };
        let ps_stage = IntelStageCode {
            code_va: ps_buf.pa,
            simd_width: bin.fragment.simd_width,
            grf_count: bin.fragment.grf_count,
            dispatch_grf_start: bin.fragment.dispatch_grf_start,
            slm_bytes: 0,
            uses_discard: bin.fragment.uses_discard,
            reads_fragcoord: bin.fragment.reads_fragcoord,
        };
        let copies = bin.bank_copies();
        let varying_count = bin.varyings.len().min(32) as u8;
        let mut varying_flat_mask = 0u32;
        for v in &bin.varyings {
            if v.interp == InterpMode::Flat && (v.param_idx as u32) < 32 {
                varying_flat_mask |= 1u32 << v.param_idx;
            }
        }
        let samplers: Vec<SamplerState> = bin
            .textures
            .iter()
            .map(|t| SamplerState::new(t.filter, t.wrap, t.wrap))
            .collect();

        if let Some(old) = self.pipelines.insert(
            (s.id, id),
            IntelPipe {
                bin,
                copies,
                vs_buf,
                ps_buf,
                vs_stage,
                ps_stage,
                varying_count,
                varying_flat_mask,
                blend_flags: blob.desc.blend,
                samplers,
            },
        ) {
            self.retired.push(old.vs_buf);
            self.retired.push(old.ps_buf);
        }
        PipeStatus::Ready
    }

    fn pipeline_destroy(&mut self, sid: u32, id: Id) -> bool {
        if let Some(old) = self.pipelines.remove(&(sid, id)) {
            self.retired.push(old.vs_buf);
            self.retired.push(old.ps_buf);
        }
        false
    }

    fn frame(
        &mut self,
        s: &mut Session,
        sid: u32,
        target: Id,
        kind: u32,
        packet: u32,
        view: &CmdView,
        now: u64,
    ) -> Option<SubmittedFrame> {
        if self.is_lost() {
            return None;
        }
        let pkt = view.frames.get(packet as usize)?;
        let passes_start = pkt.passes.off as usize;
        let passes_end = passes_start.checked_add(pkt.passes.len as usize)?;
        let passes = view.passes.get(passes_start..passes_end)?;
        let uniform_stream = exec::packet_uniforms(view, pkt)?;

        let frame = pkt.frame;
        s.frame = frame;
        let display_ready = hal_pci_window::direct(s) && self.service_display();
        let mut window_drawn = false;
        let mut deps: Vec<LentRef> = Vec::new();
        let mut total_draws_in_frame = 0u64;

        for pass in passes {
            if pass.kind != pass_kind::DRAW {
                continue;
            }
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

            let mut clear_rgba = (pass.load[0] == pass_load::CLEAR).then_some(pass.clear[0]);
            let surface = hal_pci_window::attachment(self, s, target, kind, pass,
                |gpu, key| gpu.textures.contains_key(&key))?;
            let rt = match surface {
                Surface::Scanout => {
                    if !display_ready { continue }
                    if !window_drawn {
                        self.windows.begin_scanout(self.scanout.back_slot(), sid, target, &mut clear_rgba);
                    }
                    window_drawn = true;
                    self.scanout.back().as_render_target()
                }
                Surface::Texture(cid) => {
                    let Some(tex) = self.textures.get(&(sid, cid)) else {
                        s.stale();
                        continue;
                    };
                    s.ledger.touch(Kind::Texture, cid.index, cid.gen, frame, now);
                    tex.as_render_target()
                }
            };

            let mut cbuf_cursor = 0usize;
            self.scratch.clear();

            for d in pass_draws {
                let Some(pipe) = self.pipelines.get(&(sid, d.pipeline)) else {
                    s.stats.skipped_draws += 1;
                    continue;
                };
                let Some(vb) = self.buffers.get(&(sid, d.vb)).and_then(|b| b.buf.map(|g| (b.size, g))) else {
                    s.stats.skipped_draws += 1;
                    continue;
                };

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

                // Sampled 2D textures (`RENDER_SURFACE_STATE`) and tex-size uniforms.
                let first_tex = self.scratch.textures.len();
                self.scratch.tex_sizes.clear();
                for pt in &pipe.bin.textures {
                    let tid = buffers::id_at(view.arena, d.tex, pt.slot as usize);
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
                    self.scratch.textures.push(RenderSurfaceState::linear_2d(
                        tex.buf.pa,
                        tex.w,
                        tex.h,
                        tex.stride,
                        tex.intel_format.surface_format(),
                    ));
                    self.scratch.tex_sizes.push([tex.w as f32, tex.h as f32]);
                }
                let textures = first_tex..self.scratch.textures.len();

                let PassScratch { bank, tex_sizes, .. } = &mut self.scratch;
                if pipe.bin.pack_bank_into(&pipe.copies, &blocks, tex_sizes, bank).is_err() {
                    s.stats.skipped_draws += 1;
                    continue;
                }
                let bank_aligned_len = bank.len().next_multiple_of(16);
                bank.resize(bank_aligned_len, 0);
                let bank_off = cbuf_cursor.next_multiple_of(UBO_ALIGN);
                let vs_stage = pipe.vs_stage;
                let ps_stage = pipe.ps_stage;
                let varying_count = pipe.varying_count;
                let varying_flat_mask = pipe.varying_flat_mask;
                let first_samp = self.scratch.samplers.len();
                self.scratch.samplers.extend_from_slice(&pipe.samplers);
                let samplers = first_samp..self.scratch.samplers.len();
                let blend_flags = pipe.blend_flags;
                let geom_words = pipe.bin.geometry_words as u32;
                let inst_words = pipe.bin.instance_words as u32;

                let cbuf_slice = if bank_aligned_len != 0 {
                    let end = bank_off + bank_aligned_len;
                    if self.ensure_cbuf_capacity(end).is_err() {
                        s.stats.skipped_draws += 1;
                        continue;
                    }
                    self.dev.alloc.write_buf(&self.cbuf_arena, bank_off, &self.scratch.bank);
                    cbuf_cursor = end;
                    Some((bank_off, bank_aligned_len))
                } else {
                    None
                };

                let geom_stride = (geom_words * 4).max(4);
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
                    let vcount = ((vb.0 as u32) / geom_stride).max(1);
                    (vcount, 0u32, Some((idx_va, idx_ty, idx_count)))
                } else {
                    let vcount = d.index[1];
                    if vcount == 0 {
                        continue;
                    }
                    (vcount, d.index[0], None)
                };

                let Some(vp) = build_viewport(pass.viewport, d.scissor, rt.width, rt.height) else {
                    continue;
                };

                let blend = if d.flags & Draw::BLEND == 0 || blend_flags & pipeline_blend::RAW != 0 {
                    BlendMode::Opaque
                } else if blend_flags & pipeline_blend::ADD != 0 {
                    BlendMode::Additive
                } else {
                    BlendMode::PremultipliedAlpha
                };

                let whole = (d.inst_ranges.len == 0).then_some([d.inst.off, d.inst.count]);
                let runs = buffers::read_pairs(view.arena, d.inst_ranges).chain(whole);

                let inst_gpu = if inst_words > 0 {
                    let Some(ig) = self.buffers.get(&(sid, d.inst.id)).and_then(|b| b.buf.map(|g| (b.size, g))) else {
                        s.stats.skipped_draws += 1;
                        continue;
                    };
                    Some(ig)
                } else {
                    None
                };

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
                    let first_vb = self.scratch.vertex_bufs.len();
                    self.scratch.vertex_bufs.push(VertexBufferDesc {
                        gpu_va: vb.1.pa,
                        size_bytes: vb.0.min(u64::from(u32::MAX)) as u32,
                        stride_bytes: geom_stride.min(u32::from(u16::MAX)) as u16,
                        instanced: false,
                    });
                    if let Some((inst_size, inst_buf)) = inst_gpu {
                        let byte_off = u64::from(first_row) * u64::from(inst_stride);
                        if byte_off >= inst_size {
                            continue;
                        }
                        let avail = (inst_size - byte_off).min(u64::from(u32::MAX)) as u32;
                        self.scratch.vertex_bufs.push(VertexBufferDesc {
                            gpu_va: inst_buf.pa + byte_off,
                            size_bytes: avail,
                            stride_bytes: inst_stride.min(u32::from(u16::MAX)) as u16,
                            instanced: true,
                        });
                    }
                    self.scratch.draws.push(PreparedDraw {
                        vs_stage,
                        ps_stage,
                        vertex_count,
                        instance_count: instances,
                        draw_start,
                        index_buf,
                        vertex_bufs: first_vb..self.scratch.vertex_bufs.len(),
                        cbuf_slice,
                        textures: textures.clone(),
                        samplers: samplers.clone(),
                        varying_count,
                        varying_flat_mask,
                        blend,
                        viewport: vp,
                    });
                    emitted_any = true;
                }
                if emitted_any {
                    s.stats.draws += 1;
                    total_draws_in_frame += 1;
                }
            }

            // Flush any newly mapped shaders/buffers/textures in PPGTT before hardware submit.
            if let Err(e) = self.flush_mmu_if_dirty() {
                SUBMIT_ERRORS.fetch_add(1, Ordering::Relaxed);
                eprintln!("[hal-intel] PPGTT invalidation failed: {e:?}");
                self.hung = self.dev.is_hung(&e);
                return None;
            }

            // Submit the pass directly to Intel GPU hardware via BCS0 + RCS0 command rings!
            let scratch = &self.scratch;
            let submit_res = if !scratch.draws.is_empty() {
                let cbuf_base = self.cbuf_arena.pa;
                let calls: Vec<IntelDrawCall<'_>> = scratch
                    .draws
                    .iter()
                    .map(|p| IntelDrawCall {
                        vertex_shader: p.vs_stage,
                        fragment_shader: p.ps_stage,
                        draw_mode: DrawMode::Triangles,
                        vertex_count: p.vertex_count,
                        instance_count: p.instance_count,
                        draw_start: p.draw_start,
                        index_buf: p.index_buf,
                        vertex_bufs: &scratch.vertex_bufs[p.vertex_bufs.clone()],
                        uniform_buf: p
                            .cbuf_slice
                            .map(|(off, len)| RenderSurfaceState::buffer(cbuf_base + off as u64, len as u32)),
                        textures: &scratch.textures[p.textures.clone()],
                        samplers: &scratch.samplers[p.samplers.clone()],
                        varying_count: p.varying_count,
                        varying_flat_mask: p.varying_flat_mask,
                        blend: p.blend,
                        depth_test: false,
                        viewport: p.viewport,
                    })
                    .collect();
                self.dev.submit_frame(&self.clock, rt, clear_rgba, &calls).map(|_| ())
            } else if let Some(clear) = clear_rgba {
                self.dev.submit_clear(&self.clock, rt, clear).map(|_| ())
            } else {
                Ok(())
            };

            if let Err(err) = submit_res {
                SUBMIT_ERRORS.fetch_add(1, Ordering::Relaxed);
                eprintln!("[hal-intel] hardware submit error (frame {frame}): {err:?}");
                self.hung = self.dev.is_hung(&err);
                return None;
            }
        }

        if window_drawn {
            self.windows.finish_scanout(self.scanout.back_slot(), sid, target);
            self.present_window_frame();
        }

        s.stats.frames += 1;
        FRAMES_SUBMITTED.fetch_add(1, Ordering::Relaxed);
        DRAWS_SUBMITTED.fetch_add(total_draws_in_frame, Ordering::Relaxed);
        Some(SubmittedFrame { deps, window: window_drawn })
    }

    fn completes_inline(&self) -> bool {
        true
    }

    fn snapshot(&mut self, s: &mut Session, window: Id, req: u32) {
        let Some(px) = self.read_window(s, Some(window)) else {
            s.events.readback(req, readback::STALE, [0; 4], None);
            return;
        };
        s.events.readback(
            req,
            readback::OK,
            [0, 0, px.w, px.h],
            Some(Lease::from_vec(px.rgba, 0)),
        );
    }

    fn window_closed(&mut self, sid: u32, id: Id) {
        self.windows.closed(sid, Some(id));
    }

    fn os(&mut self, sid: u32, cmd: exec::OsCmd) -> bool {
        self.displays.os(sid, &cmd)
    }
}

impl<M: Mmio + Send, G: Mmio + Send, A: GpuAlloc + Send, C: Clock + Send, I: InputPoller> Backend
    for IntelBackend<M, G, A, C, I>
{
    fn info(&self) -> HalInfo {
        let fb = self.scanout.front();
        let kind = if self.dev.profile.is_integrated {
            device_kind::INTEGRATED
        } else {
            device_kind::DISCRETE
        };
        let mut info = HalInfo {
            backend: backend_id::INTEL,
            dialect: self.shader_dialect,
            flags: info_flags::DIRECT_DISPLAY | info_flags::DISPLAY_CLOCK | info_flags::DEVICE_RESET,
            formats: (1 << format::RGBA8)
                | (1 << format::BGRA8)
                | (1 << format::R8)
                | (1 << format::RG8)
                | (1 << format::RGBA32F)
                | (1 << format::R32F)
                | (1 << format::R32UINT),
            max_workgroup_size: [1024, 1024, 1024],
            max_workgroup_invocations: 1024,
            msaa: 1,
            dpi: 1.0,
            max_texture: 16384,
            max_window: [fb.width, fb.height],
            max_buffer: 256 << 20,
            working_set: self.dev.lmem_size.max(256 << 20),
            vendor_id: u32::from(PCI_VENDOR_INTEL),
            device_kind: kind,
            uniform_align: UNIFORM_ALIGN,
            ..Default::default()
        };
        info.set_device_name(self.dev.profile.name);
        info
    }

    fn submit(&mut self, world: &mut World, session: u32, view: &CmdView) {
        exec::submit(self, world, session, view);
        self.report_hang(world);
        self.displays.flush(world);
        if !self.retired.is_empty() {
            if let Err(e) = self.flush_mmu_if_dirty() {
                eprintln!("[hal-intel] pending DMA release: {e:?}");
            }
        }
    }

    fn step(&mut self, world: &mut World, session: u32) {
        self.recover(world);
        exec::step_timers(world, session);
        if !world.session(session).is_some_and(hal_pci_window::direct) { return }
        self.service_display();
        self.drain_input(world, session);
        self.windows.step(world, session, DISPLAY_PERIOD_NS);
    }

    fn next_due(&self, world: &World, session: u32) -> Option<u64> {
        self.windows.next_due(world, session).into_iter().chain(self.resets.due()).min()
    }

    fn begin_window_read(&mut self, world: &mut World, session: u32, window: Option<Id>) -> Option<WindowRead> {
        self.read_window(world.session(session)?, window).map(WindowRead::Ready)
    }

    fn host_gpu(&mut self) -> Option<&mut dyn Gpu> {
        Some(self)
    }

    fn session_opened(&mut self, world: &mut World, session: u32) {
        self.windows.session_opened(world, session);
    }

    fn session_closed(&mut self, _world: &mut World, session: u32) {
        self.windows.closed(session, None);
        self.release_resources(Some(session));
    }
}

#[cfg(all(test, target_os = "linux"))]
mod tests {
    use super::*;
    use makepad_hal::direct::DisplayInventory;
    use makepad_hal::events::HalEvent;

    /// The firmware's mode is listed under the GPU's PCI address and told to the desktop's
    /// window once its batch is done; a request for that mode is accepted, any other refused.
    #[test]
    fn the_firmware_mode_is_published_and_only_it_is_accepted() {
        let mut world = World::new();
        let desk = world.open(1);
        let app = world.open_session(2, desk, false, 1.0);
        let mut displays = ScanoutDisplays::new("GOP-1", Some("0000:00:02.0".into()), (2560, 1440, DISPLAY_HZ), NO_MODESET);
        let create = |id| exec::OsCmd::WindowCreate { id, kind: window_kind::NORMAL, parent: Id::NONE, geom: [0.0, 0.0, 2560.0, 1440.0] };
        assert!(!displays.os(desk, &create(Id::new(1, 1))), "the executor still places the window");
        assert!(!displays.os(app, &create(Id::new(2, 1))));
        let asks = [
            (1, DisplayCommand::Mode { name: "GOP-1".into(), mode: None }, None),
            (2, DisplayCommand::Mode { name: "GOP-1".into(), mode: Some("2560x1440@60".into()) }, None),
            (3, DisplayCommand::Mode { name: "GOP-1".into(), mode: Some("2560x1440@59.94".into()) }, None),
            (4, DisplayCommand::Mode { name: "GOP-1".into(), mode: Some("2560x1440@144".into()) }, Some(NO_MODESET.to_string())),
            (5, DisplayCommand::Mode { name: "GOP-1".into(), mode: Some("1920x1080".into()) }, Some(NO_MODESET.to_string())),
            (6, DisplayCommand::Source("DP-1".into()), Some("there is no output DP-1".to_string())),
            (7, DisplayCommand::Pacing(DisplayPacing::Fastest), Some("GOP-1 is the only output, in one mode".to_string())),
        ];
        for (req, command, _) in &asks {
            assert!(displays.os(desk, &exec::OsCmd::DirectDisplay { req: *req, command: command.clone() }));
        }
        displays.flush(&mut world);
        let mut answers = Vec::new();
        let mut inventories = Vec::new();
        world.session_mut(desk).unwrap().events.drain_with(|mut event, payload| {
            event.data.off = 0;
            match event.decode(payload) {
                Some(HalEvent::DirectDisplays { window, generation, inventory }) => {
                    inventories.push((window, generation, DisplayInventory::read(inventory).unwrap().snapshot));
                }
                Some(HalEvent::DirectDisplayResult { req, ok, message, .. }) => {
                    answers.push((req, (!ok).then(|| String::from_utf8_lossy(message).into_owned())));
                }
                _ => {}
            }
        });
        let [(window, 1, snapshot)] = inventories.as_slice() else { panic!("one inventory for the desktop: {inventories:?}") };
        assert_eq!(*window, Id::new(1, 1));
        let output = &snapshot.outputs[0];
        assert_eq!((output.name.as_str(), output.pci.as_deref(), output.width, output.height), ("GOP-1", Some("0000:00:02.0"), 2560, 1440));
        assert_eq!(output.modes.len(), 1);
        assert_eq!((snapshot.screens.len(), snapshot.screens[0].primary), (1, true));
        assert_eq!(answers, asks.iter().map(|(req, _, refusal)| (*req, refusal.clone())).collect::<Vec<_>>());
        let mut told_app = false;
        world.session_mut(app).unwrap().events.drain_with(|_, _| told_app = true);
        assert!(!told_app, "an app's window is no desktop");
    }
}

#[cfg(test)]
mod clock_tests {
    use super::*;
    use std::cell::{Cell, RefCell};
    use std::sync::atomic::AtomicBool;
    use std::sync::{Condvar, Mutex};
    use std::time::{Duration, Instant};

    static FUTEX: (Mutex<()>, Condvar) = (Mutex::new(()), Condvar::new());

    thread_local! {
        static SLEEPS: Cell<u32> = const { Cell::new(0) };
        /// The errno a refused sleep returns at once.
        static REFUSE: Cell<i32> = const { Cell::new(0) };
        /// Runs once the clock has armed, before the kernel would compare the word.
        static ON_ENTRY: RefCell<Option<Arc<dyn Fn() + Send + Sync>>> = const { RefCell::new(None) };
    }

    extern "C" fn now() -> u64 {
        static START: std::sync::OnceLock<Instant> = std::sync::OnceLock::new();
        START.get_or_init(Instant::now).elapsed().as_nanos() as u64
    }

    extern "C" fn futex_wait(word: *const u32, expected: u32, timeout_ns: i64) -> i32 {
        SLEEPS.set(SLEEPS.get() + 1);
        if REFUSE.get() != 0 { return REFUSE.get() }
        if let Some(wake) = ON_ENTRY.take() { wake() }
        let guard = FUTEX.0.lock().unwrap();
        // SAFETY: the clock that passed its own wake word outlives this call.
        let word = unsafe { AtomicU32::from_ptr(word.cast_mut()) };
        if word.load(Ordering::Acquire) != expected { return -11 }
        let (_guard, timeout) = FUTEX.1.wait_timeout_while(guard, Duration::from_nanos(timeout_ns as u64), |_| {
            word.load(Ordering::Acquire) == expected
        }).unwrap();
        if timeout.timed_out() { -110 } else { 0 }
    }

    extern "C" fn futex_wake(_: *const u32, _: u32) -> u32 {
        let _guard = FUTEX.0.lock().unwrap();
        FUTEX.1.notify_all();
        1
    }

    fn clock() -> PalClock {
        SLEEPS.set(0);
        PalClock { monotonic_ns: now, futex_wait, futex_wake, wake: Arc::default() }
    }

    const LONG_NS: u64 = 10_000_000_000;

    fn wait_ns(clock: &PalClock, ns: u64) -> u64 {
        let start = now();
        clock.wait(ns);
        now() - start
    }

    #[test]
    fn a_wake_before_or_while_parking_is_not_lost() {
        let clock = clock();
        let wake = clock.waker();
        wake();
        assert!(wait_ns(&clock, LONG_NS) < LONG_NS);
        assert_eq!(SLEEPS.get(), 0, "a wake since the last check prevents the sleep");
        ON_ENTRY.set(Some(wake));
        assert!(wait_ns(&clock, LONG_NS) < LONG_NS);
        assert_eq!(SLEEPS.get(), 1);
    }

    #[test]
    fn a_timed_out_or_refused_sleep_leaves_the_next_one_wakeable() {
        let clock = clock();
        assert!(wait_ns(&clock, 1_000_000) >= 1_000_000);
        ON_ENTRY.set(Some(clock.waker()));
        assert!(wait_ns(&clock, LONG_NS) < LONG_NS);
        // EINTR, EAGAIN without a wake (RT mode), EINVAL.
        for errno in [-4, -11, -22] {
            REFUSE.set(errno);
            assert!(wait_ns(&clock, 100_000) >= 100_000, "a refused sleep keeps its length");
        }
        REFUSE.set(0);
        ON_ENTRY.set(Some(clock.waker()));
        assert!(wait_ns(&clock, LONG_NS) < LONG_NS);
        SLEEPS.set(0);
        assert!(wait_ns(&clock, SPIN_WAIT_NS - 1) >= SPIN_WAIT_NS - 1);
        assert_eq!(SLEEPS.get(), 0, "a short wait spins");
    }

    #[test]
    fn completions_racing_the_park_all_arrive() {
        let clock = clock();
        let wake = clock.waker();
        let done = Arc::new(AtomicBool::new(false));
        let start = now();
        std::thread::scope(|s| {
            let done = &done;
            s.spawn(move || for _ in 0..2_000 {
                while done.load(Ordering::Acquire) { std::thread::yield_now() }
                done.store(true, Ordering::Release);
                wake();
            });
            for _ in 0..2_000 {
                while !done.load(Ordering::Acquire) { clock.wait(LONG_NS) }
                done.store(false, Ordering::Release);
            }
        });
        assert!(now() - start < LONG_NS, "a missed wake sleeps the whole wait");
    }
}

/// Runs in the shader compiler's harness, the one with mock hardware.
#[cfg(all(test, not(feature = "gpu-pci")))]
mod hang_tests {
    use super::*;
    use crate::{compile_intel_quad, TestSend};
    use makepad_hal::buffers::{CmdWriter, EventStore};
    use makepad_hal::events::HalEvent;
    use makepad_os_intel::mock_hw::{FakeClock, MockIntelHw};
    use std::sync::Mutex;

    #[test]
    fn intel_backend_resets_a_hung_gpu_and_draws_again() {
        let shader = compile_intel_quad(IntelArch::XeHpg);
        let (w, h) = (64u32, 32u32);
        let (hw, ggtt, alloc, dev_id, ggtt_bytes) = MockIntelHw::new(IntelGpuGen::XeHpg, 8 * 1024 * 1024, w, h);
        let hw_probe = hw.clone();
        let hal = Hal::new();
        let setup = Mutex::new(Some((TestSend(hw), TestSend(ggtt), TestSend(alloc), dev_id, ggtt_bytes)));
        hal.register_backend(
            backend_id::INTEL,
            Box::new(move |_ctx: &BackendCtx| {
                let (hw, ggtt, alloc, dev_id, ggtt_bytes) = setup.lock().unwrap().take().ok_or("already opened")?;
                let clock = TestSend(FakeClock::default());
                let mut dev = IntelDevice::init(hw, ggtt, ggtt_bytes, &clock, alloc, dev_id).map_err(|e| format!("{e:?}"))?;
                let buf = dev.alloc.alloc_gpu((w * h * 4) as usize, PAGE_SIZE).ok_or("fb OOM")?;
                let fb = FbTarget { buf, ggtt_offset: None, width: w, height: h, stride_bytes: w * 4,
                    format: ColorTargetFormat::Bgra8888Linear, owned: true };
                Ok(Box::new(IntelBackend::from_device(dev, clock, NoInput, fb)?) as Box<dyn Backend>)
            }),
        );
        hal.clock_set(1_000_000_000);
        let info = hal.open(&OpenReq { backend: backend_id::INTEL, app_key: 0xA4D3, dpi_hint: 1.0, ..Default::default() });
        assert_ne!(info.flags & info_flags::DEVICE_RESET, 0);
        let sid = info.session;
        let (win, tex, pipe) = (Id::new(0, 1), Id::new(1, 1), Id::new(2, 1));
        let mut cw = CmdWriter::new(sid);
        cw.window_create(win, window_kind::NORMAL, Id::NONE, [0.0, 0.0, w as f32, h as f32], false);
        cw.texture_create(tex, usage::SAMPLED, format::RGBA8, 4, 4, [1, 1], Attr::default());
        let blob = CmdWriter::pipeline_blob(PipelineDesc::default(), &shader, &[], &[]);
        cw.pipeline_create(pipe, dialect::INTEL_XE, Attr::default(), &blob);
        hal.submit(&cw.buf());

        let clear = |frame: u64, green: f32| {
            let mut cw = CmdWriter::new(sid);
            cw.frame_begin(frame, FrameMeta::default());
            cw.pass(Pass { kind: pass_kind::DRAW, color: [Id::NONE; 4], depth: Id::NONE, load: [pass_load::CLEAR; 5],
                clear: [[0.0, green, 0.0, 1.0]; 4], ..Default::default() });
            cw.frame_end(win, target::WINDOW);
            hal.submit(&cw.buf());
        };
        let green = || hal.window_pixels(sid, Some(win)).unwrap().rgba[1];
        let events = || {
            let mut store = EventStore::new(sid, 64, 4096);
            let mut buf = store.buf();
            let n = hal.pump(0, &mut buf);
            let (mut lost, mut reset, mut pipes) = (0, 0, 0);
            for (_, ev) in store.reader(n, buf.arena_len) {
                match ev {
                    HalEvent::DeviceLost { .. } => lost += 1,
                    HalEvent::DeviceReset { .. } => reset += 1,
                    HalEvent::PipelineReady { pipeline } if pipeline == pipe => pipes += 1,
                    _ => {}
                }
            }
            (lost, reset, pipes)
        };
        clear(1, 1.0);
        assert_eq!((green(), events()), (255, (0, 0, 1)));
        let live = hw_probe.live_allocations().len();

        // A frame hangs, and so would the reset. The sessions hear of it once.
        hw_probe.hang(false);
        clear(2, 0.0);
        clear(3, 0.0);
        assert_eq!(hw_probe.resets(), 0);
        assert_eq!(events(), (1, 0, 0));
        assert_eq!(hw_probe.resets(), 0, "the first reset waits");
        for (wait_ms, resets) in [(100, 1), (199, 1), (1, 2), (399, 2)] {
            hal.clock_advance(wait_ms * 1_000_000);
            assert_eq!((events(), hw_probe.resets()), ((0, 0, 0), resets), "each wait is twice the last");
        }

        // The next reset works: objects and pipelines are made again, and frames draw.
        hw_probe.hang(true);
        hal.clock_advance(1_000_000);
        assert_eq!((events(), hw_probe.resets()), ((0, 1, 1), 3));
        clear(4, 0.0);
        assert_eq!(green(), 0);
        clear(5, 1.0);
        assert_eq!((green(), events()), (255, (0, 0, 0)));
        assert_eq!(hw_probe.live_allocations().len(), live);
        assert!(hal.close(sid));
        hal.before_exit();
    }
}
