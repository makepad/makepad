//! Hardware AMD GCN5 / RDNA2 / RDNA3 / RDNA3.5 / RDNA4 backend for `makepad-hal` on MakepadOS.
//!
//! Drives AMD Embedded Ryzen APUs (Raven/Picasso/Renoir/Lucienne/Cezanne `GFX9`,
//! Van Gogh/Rembrandt/Mendocino/Raphael `GFX10.3`, Phoenix/Hawk Point `GFX11`,
//! Strix Point/Strix Halo/Krackan `GFX11.5`) and discrete Navi 2x/3x/4x GPUs directly via
//! `makepad_os_amd::AmdDevice` (VRAM IP Discovery, 4-level 48-bit GPU VM `VM_CONTEXT0`,
//! SDMA0 ring, CP GFX PM4 Type-3 3D pipeline, and DCN tear-free VSync scanout page-flips)
//! and `makepad_os_amd_isa` (`MKPAMD1` compiled GCN5/RDNA2/RDNA3 draw shaders).
//!
//! Zero software rasterizer: every pass and draw call executes on AMD GPU hardware (or
//! `makepad_os_amd::mock_hw::MockAmdHw` in host integration tests).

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
use makepad_hal::{Backend, BackendCtx, FastMap, Hal, Pixels};
use makepad_os_amd::dev::AmdDevice;
use makepad_os_amd::eng3d::{
    AmdDrawCall, AmdStageCode, BlendMode, ColorTargetFormat, DrawMode, IndexType, RenderTarget,
    SqBufRsrc, SqImgRsrc, SqImgSamp, TexFormat, Viewport, UBO_ALIGN,
};
use makepad_os_amd::mmu::{VmFlags, PAGE_SIZE};
use makepad_os_amd::pci::{lookup_profile, AmdGpuFamily};
use makepad_os_amd::{AmdError, GpuAlloc, GpuBuf, MecPriority};
use makepad_os_amd_isa::binary::{block, AmdDrawBinary, BankCopy};
use makepad_os_amd_isa::isa::AmdArch;
use makepad_os_amd_isa::lower::InterpMode;
use makepad_os_core::abi::{
    KernelPalTable, PciDeviceDesc, PixelFormat, VirtioInputEvent, DMA_FLAG_CACHE_WC, EV_ABS,
    EV_KEY, EV_REL, EV_SYN,
};
use makepad_os_core::drv::{Clock, Mmio};
use makepad_os_core::pci::{
    PCI_CLASS_DISPLAY, PCI_CMD_BUS_MASTER, PCI_CMD_MEM_SPACE, PCI_COMMAND, PCI_VENDOR_AMD,
};
use std::sync::atomic::{AtomicU32, AtomicU64, Ordering};

/// Required alignment for HAL uniform stream slices (16-byte aligned; uploaded at 256-byte `UBO_ALIGN`).
const UNIFORM_ALIGN: u32 = 16;

/// Target display pacing interval (~60 Hz fallback when DCN VSync wait is disabled).
const DISPLAY_PERIOD_NS: u64 = 16_666_667;
/// The rate frames are paced at, which the display inventory reports (the GOP mode's own
/// timing is not read yet).
const DISPLAY_HZ: f64 = 1e9 / DISPLAY_PERIOD_NS as f64;
/// Why the inventory refuses a mode other than the one the firmware set.
const NO_MODESET: &str = "AMD DCN modesetting waits for the DDC/AUX and OTG timing spec: only the firmware's mode is shown";

/// Initial size of the reusable GPU uniform arena for per-frame `cbuf0` banks.
const CBUF_ARENA_INIT: usize = 64 * 1024;

// Verify HAL uniform slot ordering matches `AmdDrawBinary::block`.
const _: () = assert!(block::PASS == 0);
const _: () = assert!(block::DRAW_CALL == 1 + uniform_slot::DRAW_CALL as u16);
const _: () = assert!(block::DRAW_LIST == 1 + uniform_slot::DRAW_LIST as u16);
const _: () = assert!(block::DYN == 1 + uniform_slot::DYN as u16);
const _: () = assert!(block::SCOPE == 1 + uniform_slot::SCOPE as u16);

static FRAMES_SUBMITTED: AtomicU64 = AtomicU64::new(0);
static DRAWS_SUBMITTED: AtomicU64 = AtomicU64::new(0);
static FLIPS_SUBMITTED: AtomicU64 = AtomicU64::new(0);
static SUBMIT_ERRORS: AtomicU64 = AtomicU64::new(0);

#[cfg(feature = "selftest")]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct AmdStats {
    pub frames: u64,
    pub draws: u64,
    pub flips: u64,
    pub errors: u64,
}

#[cfg(feature = "selftest")]
pub fn stats() -> AmdStats {
    AmdStats {
        frames: FRAMES_SUBMITTED.load(Ordering::Relaxed),
        draws: DRAWS_SUBMITTED.load(Ordering::Relaxed),
        flips: FLIPS_SUBMITTED.load(Ordering::Relaxed),
        errors: SUBMIT_ERRORS.load(Ordering::Relaxed),
    }
}

/// Map a detected [`AmdGpuFamily`] to the target compiler ISA [`AmdArch`].
pub const fn arch_for_family(family: AmdGpuFamily) -> AmdArch {
    match family {
        AmdGpuFamily::Gfx9Vega => AmdArch::Gfx9Vega,
        AmdGpuFamily::Gfx10_3Rdna2 => AmdArch::Gfx10_3Rdna2,
        AmdGpuFamily::Gfx11Rdna3 | AmdGpuFamily::Gfx11_5Rdna3_5 | AmdGpuFamily::Gfx12Rdna4 => {
            AmdArch::Gfx11Rdna3
        }
    }
}

#[inline]
fn dma_barrier() {
    core::sync::atomic::fence(Ordering::SeqCst);
}

/// Bounds-checked volatile MMIO window over a kernel-mapped PCIe BAR (`BAR5` UC or `BAR2` WC).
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
        // SAFETY: `base_va..base_va + size` is a kernel-mapped PCIe BAR; bounds checked above.
        unsafe { ((self.base_va + u64::from(off)) as *const u8).read_volatile() }
    }

    fn r16(&self, off: u32) -> u16 {
        if u64::from(off) + 2 > self.size {
            return u16::MAX;
        }
        // SAFETY: `base_va..base_va + size` is a kernel-mapped PCIe BAR; bounds checked above.
        unsafe { ((self.base_va + u64::from(off)) as *const u16).read_volatile() }
    }

    fn r32(&self, off: u32) -> u32 {
        if u64::from(off) + 4 > self.size {
            return u32::MAX;
        }
        // SAFETY: `base_va..base_va + size` is a kernel-mapped PCIe BAR; bounds checked above.
        unsafe { ((self.base_va + u64::from(off)) as *const u32).read_volatile() }
    }

    fn r64(&self, off: u32) -> u64 {
        if u64::from(off) + 8 > self.size {
            return u64::MAX;
        }
        // SAFETY: `base_va..base_va + size` is a kernel-mapped PCIe BAR; bounds checked above.
        unsafe { ((self.base_va + u64::from(off)) as *const u64).read_volatile() }
    }

    fn w8(&self, off: u32, v: u8) {
        if u64::from(off) + 1 > self.size {
            return;
        }
        // SAFETY: `base_va..base_va + size` is a kernel-mapped PCIe BAR; bounds checked above.
        unsafe { ((self.base_va + u64::from(off)) as *mut u8).write_volatile(v) }
    }

    fn w16(&self, off: u32, v: u16) {
        if u64::from(off) + 2 > self.size {
            return;
        }
        // SAFETY: `base_va..base_va + size` is a kernel-mapped PCIe BAR; bounds checked above.
        unsafe { ((self.base_va + u64::from(off)) as *mut u16).write_volatile(v) }
    }

    fn w32(&self, off: u32, v: u32) {
        if u64::from(off) + 4 > self.size {
            return;
        }
        // SAFETY: `base_va..base_va + size` is a kernel-mapped PCIe BAR; bounds checked above.
        unsafe { ((self.base_va + u64::from(off)) as *mut u32).write_volatile(v) }
    }

    fn w64(&self, off: u32, v: u64) {
        if u64::from(off) + 8 > self.size {
            return;
        }
        // SAFETY: Single 64-bit PCIe QWORD TLP write (required by AMD BAR2 doorbell hardware).
        unsafe { ((self.base_va + u64::from(off)) as *mut u64).write_volatile(v) }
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

/// A word nobody wakes: a bounded sleep is a `futex_wait` on it with a timeout.
static NEVER_WOKEN: AtomicU32 = AtomicU32::new(0);

/// Below this much time left a wait spins: a sleep would cost about what it saves.
const SPIN_WAIT_NS: u64 = 15_000;

impl Clock for PalClock {
    fn now_ns(&self) -> u64 {
        (self.pal.monotonic_ns)()
    }

    /// Sleeps in `futex_wait` while at least `SPIN_WAIT_NS` is left, spins for the rest; never
    /// yields.
    fn wait(&self, ns: u64) {
        if ns == 0 {
            return;
        }
        let start = (self.pal.monotonic_ns)();
        loop {
            let elapsed = (self.pal.monotonic_ns)().wrapping_sub(start);
            if elapsed >= ns {
                break;
            }
            let rem = ns - elapsed;
            if rem >= SPIN_WAIT_NS {
                // -EINVAL: the kernel refused the sleep; spin and look at the clock again.
                if (self.pal.futex_wait)(NEVER_WOKEN.as_ptr(), 0, rem.min(i64::MAX as u64) as i64) == -22 {
                    core::hint::spin_loop();
                }
            } else {
                core::hint::spin_loop();
            }
        }
    }
}

/// Coherent DMA allocator (`KernelPalTable::dma_alloc`/`dma_free`) + optional WC BAR0 VRAM window
/// (used by `AmdDevice::init` to read the VRAM-top IP Discovery binary table).
pub struct PalAmdAlloc {
    pal: &'static KernelPalTable,
    vram_va: u64,
    vram_len: u64,
}

impl PalAmdAlloc {
    pub const fn new(pal: &'static KernelPalTable, vram_va: u64, vram_len: u64) -> Self {
        Self { pal, vram_va, vram_len }
    }
}

impl GpuAlloc for PalAmdAlloc {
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

    fn vram_size(&self) -> u64 {
        self.vram_len
    }

    fn read_vram(&self, offset: u64, dst: &mut [u8]) -> bool {
        if self.vram_va == 0 || self.vram_len == 0 {
            return false;
        }
        let Some(end) = offset.checked_add(dst.len() as u64) else {
            return false;
        };
        if end > self.vram_len {
            return false;
        }
        if dst.is_empty() {
            return true;
        }
        dma_barrier();
        // SAFETY: `vram_va..vram_va + vram_len` is a valid WC BAR0 mapping; bounds checked above.
        unsafe {
            core::ptr::copy_nonoverlapping(
                (self.vram_va + offset) as *const u8,
                dst.as_mut_ptr(),
                dst.len(),
            );
        }
        true
    }

    fn write_vram(&mut self, offset: u64, src: &[u8]) -> bool {
        if self.vram_va == 0 || self.vram_len == 0 {
            return false;
        }
        let Some(end) = offset.checked_add(src.len() as u64) else {
            return false;
        };
        if end > self.vram_len {
            return false;
        }
        if src.is_empty() {
            return true;
        }
        // SAFETY: `vram_va..vram_va + vram_len` is a valid WC BAR0 mapping; bounds checked above.
        unsafe {
            core::ptr::copy_nonoverlapping(
                src.as_ptr(),
                (self.vram_va + offset) as *mut u8,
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
pub fn find_all_amd_gpus(pal: &'static KernelPalTable) -> Vec<(u32, PciDeviceDesc, AmdArch)> {
    let mut found = Vec::new();
    if pal.version < 4 {
        return found;
    }
    let count = (pal.pci_device_count)();
    for idx in 0..count {
        let mut desc = PciDeviceDesc::default();
        if (pal.pci_device_info)(idx, &mut desc) == 0
            && desc.vendor_id == PCI_VENDOR_AMD
            && desc.class == PCI_CLASS_DISPLAY
        {
            let profile = lookup_profile(desc.device_id)
                .unwrap_or_else(|| makepad_os_amd::pci::fallback_profile(desc.device_id));
            let arch = arch_for_family(profile.family);
            found.push((idx, desc, arch));
        }
    }
    found
}

pub fn find_amd_gpu(pal: &'static KernelPalTable) -> Option<(u32, PciDeviceDesc, AmdArch)> {
    find_all_amd_gpus(pal).into_iter().next()
}

/// Returns true if an AMD display controller (`0x1002`, PCI class `0x03`) is present on this machine.
#[allow(dead_code)]
pub fn has_amd_gpu(pal: &'static KernelPalTable) -> bool {
    find_amd_gpu(pal).is_some()
}

/// Scanout framebuffer descriptor owned or borrowed by `AmdBackend`.
#[derive(Clone, Copy, Debug)]
pub struct FbTarget {
    pub buf: GpuBuf,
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

/// Scanout buffering policy for `AmdBackend`.
#[derive(Clone, Copy, Debug)]
pub enum ScanoutMode {
    /// Single target (UEFI GOP safe handoff or offscreen surface).
    Single(FbTarget),
    /// Double-buffered tear-free DCN scanout: renders into backbuffer, then atomically flips DCN primary.
    DoubleBuffered {
        bufs: [FbTarget; 2],
        front_idx: usize,
        wait_vsync: bool,
    },
}

impl ScanoutMode {
    fn targets(&self) -> &[FbTarget] {
        match self {
            Self::Single(fb) => core::slice::from_ref(fb),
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

struct AmdTex {
    w: u32,
    h: u32,
    format: u32,
    amd_format: TexFormat,
    bpp: u32,
    stride: u32,
    buf: GpuBuf,
}

impl AmdTex {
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

struct AmdBuf {
    size: u64,
    buf: Option<GpuBuf>,
    cpu: Option<Vec<u8>>,
}

struct AmdPipe {
    bin: AmdDrawBinary,
    copies: Vec<BankCopy>,
    vs_buf: GpuBuf,
    ps_buf: GpuBuf,
    vs_stage: AmdStageCode,
    ps_stage: AmdStageCode,
    varying_count: u8,
    varying_flat_mask: u32,
    blend_flags: u32,
    samplers: Vec<SqImgSamp>,
}

struct PreparedDraw {
    vs_stage: AmdStageCode,
    ps_stage: AmdStageCode,
    vertex_count: u32,
    instance_count: u32,
    draw_start: u32,
    index_buf: Option<(u64, IndexType, u32)>,
    vertex_bufs: Vec<SqBufRsrc>,
    cbuf_slice: Option<(usize, usize)>,
    textures: Vec<SqImgRsrc>,
    samplers: Vec<SqImgSamp>,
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

/// Real hardware AMD GCN5 / RDNA2 / RDNA3 / RDNA3.5 / RDNA4 `makepad_hal::Backend` + `exec::Gpu`.
pub struct AmdBackend<M: Mmio + Send, D: Mmio + Send, A: GpuAlloc + Send, C: Clock + Send, I: InputPoller> {
    pub(crate) dev: AmdDevice<M, D, A>,
    pub(crate) clock: C,
    input: I,
    scanout: ScanoutMode,
    dummy_tex: AmdTex,
    cbuf_arena: GpuBuf,
    mmu_dirty: bool,
    textures: FastMap<(u32, Id), AmdTex>,
    buffers: FastMap<(u32, Id), AmdBuf>,
    pipelines: FastMap<(u32, Id), AmdPipe>,
    pointer: PointerState,
    windows: DisplayWindows,
    pub(crate) shader_dialect: u32,
    /// None services pending flips. Some arms a finished backbuffer.
    pub(crate) present: Option<Box<dyn FnMut(u64, Option<FbTarget>) -> (bool, Option<u64>) + Send>>,
    pending_flip: bool,
    local_flips: u64,
    displays: ScanoutDisplays,
    #[cfg(feature = "gpu-pci")]
    _standalone: Option<crate::gpu_registry::HostDriver>,
}

/// A compute dispatch the hardware accepted.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ComputeTicket {
    /// Ran on CP GFX RB0 and has completed.
    Done,
    /// In flight on a MEC queue until its fence reaches `seq`.
    Queued { priority: MecPriority, seq: u64 },
}

pub type LiveAmdBackend = AmdBackend<PalPciBarMmio, PalPciBarMmio, PalAmdAlloc, PalClock, PalInput>;

impl LiveAmdBackend {
    /// Initialize AMD GPU hardware over `KernelPalTable` v4 PCIe BARs (`BAR0` VRAM WC,
    /// `BAR2` Doorbell WC, `BAR5` Register MMIO UC) and coherent DMA.
    pub fn open_live(pal: &'static KernelPalTable) -> Result<Self, String> {
        let (index, desc, _) =
            find_amd_gpu(pal).ok_or_else(|| "no AMD PCI display controller (0x1002) found".to_string())?;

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
        if desc.vendor_id != PCI_VENDOR_AMD || desc.class != PCI_CLASS_DISPLAY
            || (pal.pci_device_info)(index, &mut current) != 0 || current != desc
        {
            return Err("AMD PCI display controller changed".into());
        }

        #[cfg(feature = "gpu-pci")]
        owner.activate(index)?;
        let mut command = 0;
        if (pal.pci_config_read32)(index, PCI_COMMAND, &mut command) != 0 || command == u32::MAX
            || (pal.pci_config_write32)(index, PCI_COMMAND,
                (command & 0xffff) | u32::from(PCI_CMD_MEM_SPACE | PCI_CMD_BUS_MASTER)) != 0
        {
            return Err("cannot enable AMD PCI memory and DMA".into());
        }

        let map_bar = |bar: u8, wc: u32| -> Result<(u64, u64), String> {
            let (mut va, mut size) = (0u64, 0u64);
            let rc = (pal.pci_map_bar)(index, bar, wc, &mut va, &mut size);
            if rc < 0 || va == 0 || size == 0 {
                return Err(format!("AMD PCI BAR{bar} map failed (rc={rc})"));
            }
            Ok((va, size))
        };

        // BAR5: Register MMIO (uncached), BAR2: Doorbell aperture (write-combining).
        let (bar5_va, bar5_size) = map_bar(5, 0)?;
        let (bar2_va, bar2_size) = map_bar(2, 1)?;
        // BAR0: VRAM aperture (write-combining; optional if oversized ReBAR cannot fit WC window).
        let (vram_va, vram_size) = map_bar(0, 1).unwrap_or((0, 0));

        let mmio = PalPciBarMmio::new(bar5_va, bar5_size);
        let doorbell = PalPciBarMmio::new(bar2_va, bar2_size);
        let clock = PalClock::new(pal);
        let alloc = PalAmdAlloc::new(pal, vram_va, vram_size);

        let mut dev = AmdDevice::init(mmio, doorbell, &clock, alloc, desc.device_id)
            .map_err(|e| format!("AMD GPU {:04x}:{:04x} init failed: {e:?}", desc.vendor_id, desc.device_id))?;

        // Prefer UEFI GOP safe handoff; upgrade to double-buffered DCN when active DCN primary matches host PA.
        let matches_pipe = dev.dcn.as_ref().is_some_and(|d| d.state.primary_addr == pal.fb.phys_base);
        let owns_gop = matches_pipe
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
                width,
                height,
                stride_bytes,
                format,
                owned: false,
            };
            if matches_pipe {
                if let Some(back_buf) = dev.alloc.alloc_gpu(len, PAGE_SIZE) {
                    let back_fb = FbTarget {
                        buf: back_buf,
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
                    ScanoutMode::Single(gop_fb)
                }
            } else {
                ScanoutMode::Single(gop_fb)
            }
        } else {
            let (width, height) = dev
                .dcn
                .as_ref()
                .map(|d| (d.state.width.max(64), d.state.height.max(64)))
                .unwrap_or((1280, 720));
            let stride_bytes = dev.dcn.as_ref().map_or(width, |d| d.state.pitch_pixels.max(width)) * 4;
            let len = (stride_bytes as usize) * (height as usize);
            let buf_a = dev
                .alloc
                .alloc_gpu(len, PAGE_SIZE)
                .ok_or("failed to allocate AMD primary framebuffer")?;
            let fb_a = FbTarget {
                buf: buf_a,
                width,
                height,
                stride_bytes,
                format: ColorTargetFormat::Bgra8888Linear,
                owned: true,
            };
            if dev.dcn.is_some() {
                if let Some(buf_b) = dev.alloc.alloc_gpu(len, PAGE_SIZE) {
                    let fb_b = FbTarget { buf: buf_b, ..fb_a };
                    ScanoutMode::DoubleBuffered {
                        bufs: [fb_a, fb_b],
                        front_idx: 0,
                        wait_vsync: true,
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

    /// Register `LiveAmdBackend` under `backend_id::AMD` on `hal` if an AMD PCI GPU is present.
    /// Returns the detected [`AmdArch`] when registered so the caller can bind `dialect::AMDGPU`.
    pub fn register_if_present(hal: &Hal, pal: &'static KernelPalTable) -> Option<AmdArch> {
        let (_, desc, arch) = find_amd_gpu(pal)?;
        println!(
            "[hal-amd] registering AMD GPU {:04x}:{:04x} (arch={arch:?}) on backend_id::AMD",
            desc.vendor_id, desc.device_id
        );
        hal.register_backend(
            backend_id::AMD,
            Box::new(move |_ctx: &BackendCtx| {
                let backend = LiveAmdBackend::open_live(pal)?;
                Ok(Box::new(backend) as Box<dyn Backend>)
            }),
        );
        Some(arch)
    }
}

impl<M: Mmio + Send, D: Mmio + Send, A: GpuAlloc + Send, C: Clock + Send, I: InputPoller>
    AmdBackend<M, D, A, C, I>
{
    /// Construct an `AmdBackend` around an already-initialized `AmdDevice` and single framebuffer.
    #[allow(dead_code)]
    pub fn from_device(
        dev: AmdDevice<M, D, A>,
        clock: C,
        input: I,
        fb: FbTarget,
    ) -> Result<Self, String> {
        Self::from_device_with_scanout(dev, clock, input, ScanoutMode::Single(fb))
    }

    /// Construct an `AmdBackend` with explicit double-buffered DCN scanout buffers.
    #[allow(dead_code)]
    pub fn from_device_double_buffered(
        dev: AmdDevice<M, D, A>,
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

    /// Construct an `AmdBackend` around an initialized `AmdDevice` and [`ScanoutMode`].
    pub fn from_device_with_scanout(
        mut dev: AmdDevice<M, D, A>,
        clock: C,
        input: I,
        scanout: ScanoutMode,
    ) -> Result<Self, String> {
        // Establish ownership before mapping so Drop can roll back a partial GART setup.
        let dummy = dev.alloc.alloc_gpu(PAGE_SIZE, PAGE_SIZE);
        let arena = dummy.and_then(|_| dev.alloc.alloc_gpu(CBUF_ARENA_INIT, PAGE_SIZE));
        let (Some(dummy_buf), Some(cbuf_arena)) = (dummy, arena) else {
            let owned = scanout.targets().iter().filter(|fb| fb.owned).map(|fb| fb.buf);
            dev.release_gart_buffers(&clock, owned.chain(dummy))
                .map_err(|e| format!("AMD GART cleanup after allocation failure: {e:?}"))?;
            return Err("AMD dummy texture or uniform arena OOM".into());
        };
        let dummy_tex = AmdTex {
            w: 1,
            h: 1,
            format: format::RGBA8,
            amd_format: TexFormat::Rgba8Unorm,
            bpp: 4,
            stride: 256,
            buf: dummy_buf,
        };

        let mut backend = Self {
            dev,
            clock,
            input,
            scanout,
            dummy_tex,
            cbuf_arena,
            mmu_dirty: false,
            textures: FastMap::default(),
            buffers: FastMap::default(),
            pipelines: FastMap::default(),
            pointer: PointerState::default(),
            windows: DisplayWindows::default(),
            shader_dialect: dialect::AMDGPU,
            #[cfg(feature = "gpu-pci")]
            _standalone: None,
            present: None,
            pending_flip: false,
            local_flips: 0,
            displays: ScanoutDisplays::new("GOP-1", None, (scanout.front().width, scanout.front().height, DISPLAY_HZ), NO_MODESET),
        };
        let dev = &mut backend.dev;
        for fb in scanout.targets() {
            dev.gart
                .map_buf_identity(&mut dev.alloc, &fb.buf, VmFlags::DMA_RW)
                .map_err(|e| format!("AMD GART map framebuffer failed: {e:?}"))?;
        }
        dev.gart
            .map_buf_identity(&mut dev.alloc, &dummy_buf, VmFlags::DMA_RO)
            .map_err(|e| format!("AMD GART map dummy texture failed: {e:?}"))?;
        dev.gart
            .map_buf_identity(&mut dev.alloc, &cbuf_arena, VmFlags::DMA_RO)
            .map_err(|e| format!("AMD GART map uniform arena failed: {e:?}"))?;
        dev.flush_gart(&backend.clock)
            .map_err(|e| format!("AMD GART TLB flush failed: {e:?}"))?;
        Ok(backend)
    }

    #[allow(dead_code)]
    pub fn device(&self) -> &AmdDevice<M, D, A> {
        &self.dev
    }

    #[allow(dead_code)]
    pub fn flip_count(&self) -> u64 {
        self.local_flips
    }

    #[allow(dead_code)]
    /// Submit compute of `class`. AI and guest classes go to their MEC queue without waiting;
    /// [`AmdError::RingFull`] is backpressure and the caller retries the same dispatch.
    #[cfg(feature = "gpu-pci")]
    pub fn submit_compute(
        &mut self,
        class: crate::qos::GpuClass,
        dispatch: &makepad_os_amd::eng3d::AmdComputeDispatch<'_>,
    ) -> Result<ComputeTicket, AmdError> {
        self.flush_mmu_if_dirty()?;
        let Some((priority, latency_bound)) = crate::gpu_qos::amd_mec_route(class) else {
            self.dev.submit_compute(&self.clock, dispatch)?;
            return Ok(ComputeTicket::Done);
        };
        let seq = self.dev.submit_async_compute(&self.clock, priority, latency_bound, dispatch)?;
        Ok(ComputeTicket::Queued { priority, seq })
    }

    /// The PCI address saved display profiles find this GPU's output by.
    fn on_bus(mut self, bus: String) -> Self {
        self.displays.snapshot.outputs[0].pci = Some(bus);
        self
    }

    pub fn current_front_pa(&self) -> u64 {
        self.scanout.front().buf.pa
    }

    pub fn owns_gop(&self) -> bool {
        self.scanout.targets().iter().any(|fb| !fb.owned)
    }

    fn flush_mmu_if_dirty(&mut self) -> Result<(), AmdError> {
        if self.mmu_dirty {
            self.dev.flush_gart(&self.clock)?;
            self.mmu_dirty = false;
        }
        Ok(())
    }

    fn release_buffers(&mut self, buffers: impl IntoIterator<Item = GpuBuf>) {
        let result = self.dev.release_gart_buffers(&self.clock, buffers);
        self.mmu_dirty = result.is_err();
        if let Err(err) = result {
            eprintln!("[hal-amd] DMA release deferred until GART flush succeeds: {err:?}");
        }
    }

    // Collect a session's resources (or the entire backend on drop) for one invalidation.
    fn release_resources(&mut self, session: Option<u32>) {
        let mut buffers = Vec::new();
        let retiring = |sid: u32| session.is_none_or(|s| s == sid);
        for (_, tex) in self.textures.extract_if(|(sid, _), _| retiring(*sid)) {
            buffers.push(tex.buf);
        }
        for (_, buf) in self.buffers.extract_if(|(sid, _), _| retiring(*sid)) {
            buffers.extend(buf.buf);
        }
        for (_, pipe) in self.pipelines.extract_if(|(sid, _), _| retiring(*sid)) {
            buffers.extend([pipe.vs_buf, pipe.ps_buf]);
        }
        if session.is_none() {
            buffers.extend([self.dummy_tex.buf, self.cbuf_arena]);
            buffers.extend(self.scanout.targets().iter().filter(|fb| fb.owned).map(|fb| fb.buf));
        }
        if !buffers.is_empty() || self.mmu_dirty {
            self.release_buffers(buffers);
        }
    }

    fn alloc_buffer(&mut self, len: usize, flags: VmFlags, name: &str) -> Result<GpuBuf, String> {
        let buf = self.dev.alloc.alloc_gpu(len, PAGE_SIZE)
            .ok_or_else(|| format!("AmdBackend: {name} DMA OOM"))?;
        if let Err(err) = self.dev.gart.map_buf_identity(&mut self.dev.alloc, &buf, flags) {
            self.release_buffers([buf]);
            return Err(format!("AmdBackend: {name} GART map failed: {err:?}"));
        }
        self.mmu_dirty = true;
        Ok(buf)
    }

    fn ensure_cbuf_capacity(&mut self, required: usize) -> Result<(), String> {
        if required <= self.cbuf_arena.len {
            return Ok(());
        }
        let new_len = required.next_power_of_two().max(PAGE_SIZE);
        let new_buf = self.alloc_buffer(new_len, VmFlags::DMA_RO, "uniform arena")?;
        if self.cbuf_arena.len > 0 {
            let mut prev = vec![0u8; self.cbuf_arena.len];
            self.dev.alloc.read_buf(&self.cbuf_arena, 0, &mut prev);
            self.dev.alloc.write_buf(&new_buf, 0, &prev);
        }
        let old = core::mem::replace(&mut self.cbuf_arena, new_buf);
        self.release_buffers([old]);
        Ok(())
    }

    fn service_display(&mut self) -> bool {
        let Some(present) = self.present.as_mut() else { return true };
        let (ready, latched) = present(self.clock.now_ns(), None);
        if ready && self.pending_flip {
            if let ScanoutMode::DoubleBuffered { bufs, front_idx, .. } = &mut self.scanout {
                let fb = bufs[*front_idx ^ 1];
                if latched == Some(fb.buf.pa) { *front_idx ^= 1 }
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
                let back_pa = bufs[back_idx].buf.pa;
                if self.dev.dcn.is_some() {
                    match self.dev.flip_scanout(&self.clock, back_pa, *wait_vsync) {
                        Ok(_) => {
                            *front_idx = back_idx;
                            self.local_flips += 1;
                            FLIPS_SUBMITTED.fetch_add(1, Ordering::Relaxed);
                        }
                        Err(e) => {
                            SUBMIT_ERRORS.fetch_add(1, Ordering::Relaxed);
                            eprintln!("[hal-amd] DCN flip error: {e:?}");
                        }
                    }
                } else {
                    *front_idx = back_idx;
                    self.local_flips += 1;
                    FLIPS_SUBMITTED.fetch_add(1, Ordering::Relaxed);
                }
            }
            ScanoutMode::Single(fb) => {
                if self.dev.dcn.is_some() {
                    if self.dev.flip_scanout(&self.clock, fb.buf.pa, false).is_ok() {
                        self.local_flips += 1;
                        FLIPS_SUBMITTED.fetch_add(1, Ordering::Relaxed);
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

impl<M: Mmio + Send, D: Mmio + Send, A: GpuAlloc + Send, C: Clock + Send, I: InputPoller> Drop
    for AmdBackend<M, D, A, C, I>
{
    fn drop(&mut self) {
        self.release_resources(None);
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

impl<M: Mmio + Send, D: Mmio + Send, A: GpuAlloc + Send, C: Clock + Send, I: InputPoller> Gpu
    for AmdBackend<M, D, A, C, I>
{
    fn texture_create(&mut self, s: &mut Session, id: Id, t: &mut TextureObj) -> Result<(), String> {
        let Some((amd_format, bpp)) = map_hal_format(t.format) else {
            return Err(format!("AmdBackend: unsupported texture format {}", format::name(t.format)));
        };
        let w = t.w.max(1);
        let h = t.h.max(1);
        if w > 16384 || h > 16384 {
            return Err(format!("AmdBackend: texture {w}x{h} exceeds 16384 limit"));
        }
        let stride = (w * bpp).next_multiple_of(256);
        let alloc_bytes = ((stride as usize) * (h as usize)).max(PAGE_SIZE);
        let buf = self.alloc_buffer(alloc_bytes, VmFlags::DMA_RW, "texture")?;
        t.bytes = buf.len as u64;
        if let Some(old) = self.textures.insert(
            (s.id, id),
            AmdTex { w, h, format: t.format, amd_format, bpp, stride, buf },
        ) {
            self.release_buffers([old.buf]);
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
            self.release_buffers([tex.buf]);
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
            AmdBuf { size, buf: None, cpu: Some(vec![0u8; size as usize]) }
        } else {
            let alloc_len = (size as usize).max(PAGE_SIZE);
            let flags = if kind == buffer_kind::STORAGE {
                VmFlags::DMA_RW
            } else {
                VmFlags::DMA_RO
            };
            let gpu_buf = self.alloc_buffer(alloc_len, flags, "buffer")?;
            b.bytes = gpu_buf.len as u64;
            AmdBuf { size, buf: Some(gpu_buf), cpu: None }
        };
        if let Some(old) = self.buffers.insert((s.id, id), entry) {
            if let Some(buf) = old.buf {
                self.release_buffers([buf]);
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
                self.release_buffers([buf]);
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
            return PipeStatus::Failed(format!("AmdBackend expects dialect::AMDGPU, got {dialect}"));
        }
        let bin = match AmdDrawBinary::decode(blob.code) {
            Ok(b) => b,
            Err(e) => return PipeStatus::Failed(format!("MKPAMD1 decode failed: {e}")),
        };
        if bin.arch != arch_for_family(self.dev.profile.family) {
            return PipeStatus::Failed("shader ISA does not match the session GPU".into());
        }
        let vs_len = bin.vertex.code_bytes.len().max(PAGE_SIZE);
        let ps_len = bin.fragment.code_bytes.len().max(PAGE_SIZE);
        // GPU W^X: shader code pages are readable + executable, never writable.
        let vs_buf = match self.alloc_buffer(vs_len, VmFlags::SHADER_RX, "vertex shader") {
            Ok(buf) => buf,
            Err(err) => return PipeStatus::Failed(err),
        };
        let ps_buf = match self.alloc_buffer(ps_len, VmFlags::SHADER_RX, "fragment shader") {
            Ok(buf) => buf,
            Err(err) => {
                self.release_buffers([vs_buf]);
                return PipeStatus::Failed(err);
            }
        };
        self.dev.alloc.write_buf(&vs_buf, 0, &bin.vertex.code_bytes);
        self.dev.alloc.write_buf(&ps_buf, 0, &bin.fragment.code_bytes);

        let vs_stage = AmdStageCode {
            code_va: vs_buf.pa,
            rsrc1: bin.vertex.rsrc1,
            rsrc2: bin.vertex.rsrc2,
            rsrc3: 0,
            vgpr_count: bin.vertex.vgpr_count,
            sgpr_count: bin.vertex.sgpr_count,
            lds_blocks: bin.vertex.lds_blocks,
            uses_discard: false,
            reads_fragcoord: false,
            ps_input_ena: 0,
            ps_input_addr: 0,
        };
        let ps_stage = AmdStageCode {
            code_va: ps_buf.pa,
            rsrc1: bin.fragment.rsrc1,
            rsrc2: bin.fragment.rsrc2,
            rsrc3: 0,
            vgpr_count: bin.fragment.vgpr_count,
            sgpr_count: bin.fragment.sgpr_count,
            lds_blocks: bin.fragment.lds_blocks,
            uses_discard: bin.fragment.uses_discard,
            reads_fragcoord: bin.fragment.reads_fragcoord,
            ps_input_ena: bin.fragment.ps_input_ena,
            ps_input_addr: bin.fragment.ps_input_addr,
        };
        let copies = bin.bank_copies();
        let varying_count = bin.varyings.len().min(32) as u8;
        let mut varying_flat_mask = 0u32;
        for v in &bin.varyings {
            if v.interp == InterpMode::Flat && (v.param_idx as u32) < 32 {
                varying_flat_mask |= 1u32 << v.param_idx;
            }
        }
        let samplers: Vec<SqImgSamp> = bin
            .textures
            .iter()
            .map(|t| SqImgSamp::new(t.filter, t.wrap, t.wrap))
            .collect();

        if let Some(old) = self.pipelines.insert(
            (s.id, id),
            AmdPipe {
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
            self.release_buffers([old.vs_buf, old.ps_buf]);
        }
        PipeStatus::Ready
    }

    fn pipeline_destroy(&mut self, sid: u32, id: Id) -> bool {
        if let Some(old) = self.pipelines.remove(&(sid, id)) {
            self.release_buffers([old.vs_buf, old.ps_buf]);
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
        let pkt = view.frames.get(packet as usize)?;
        let passes_start = pkt.passes.off as usize;
        let passes_end = passes_start.checked_add(pkt.passes.len as usize)?;
        let passes = view.passes.get(passes_start..passes_end)?;
        let uniform_stream = exec::packet_uniforms(view, pkt)?;

        let frame = pkt.frame;
        let family = self.dev.profile.family;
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

                // Resolve sampled 2D textures (`T#`) and tex-size uniforms.
                let bound_tex_ids: Vec<Id> = buffers::read_ids(view.arena, d.tex).collect();
                let mut amd_textures: Vec<SqImgRsrc> = Vec::with_capacity(pipe.bin.textures.len());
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
                    let pitch_px = (tex.stride / tex.bpp.max(1)).max(tex.w);
                    amd_textures.push(SqImgRsrc::linear_2d(
                        family,
                        tex.buf.pa,
                        tex.w,
                        tex.h,
                        pitch_px,
                        tex.amd_format,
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
                let ps_stage = pipe.ps_stage;
                let varying_count = pipe.varying_count;
                let varying_flat_mask = pipe.varying_flat_mask;
                let samplers = pipe.samplers.clone();
                let blend_flags = pipe.blend_flags;
                let geom_words = pipe.bin.geometry_words as u32;
                let inst_words = pipe.bin.instance_words as u32;

                let cbuf_slice = if !bank.is_empty() {
                    let end = bank_off + bank_aligned_len;
                    if self.ensure_cbuf_capacity(end).is_err() {
                        s.stats.skipped_draws += 1;
                        continue;
                    }
                    self.dev.alloc.write_buf(&self.cbuf_arena, bank_off, &bank);
                    cbuf_cursor = end;
                    Some((bank_off, bank_aligned_len))
                } else {
                    None
                };

                // Geometry & index buffer setup.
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
                    let mut vbufs = Vec::with_capacity(2);
                    vbufs.push(SqBufRsrc::raw(
                        family,
                        vb.1.pa,
                        vb.0.min(u64::from(u32::MAX)) as u32,
                        geom_stride.min(u32::from(u16::MAX)) as u16,
                    ));
                    if let Some((inst_size, inst_buf)) = inst_gpu {
                        let byte_off = u64::from(first_row) * u64::from(inst_stride);
                        if byte_off >= inst_size {
                            continue;
                        }
                        let avail = (inst_size - byte_off).min(u64::from(u32::MAX)) as u32;
                        vbufs.push(SqBufRsrc::raw(
                            family,
                            inst_buf.pa + byte_off,
                            avail,
                            inst_stride.min(u32::from(u16::MAX)) as u16,
                        ));
                    }
                    prepared.push(PreparedDraw {
                        vs_stage,
                        ps_stage,
                        vertex_count,
                        instance_count: instances,
                        draw_start,
                        index_buf,
                        vertex_bufs: vbufs,
                        cbuf_slice,
                        textures: amd_textures.clone(),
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

            // Flush any newly mapped shaders/buffers/textures in `VM_CONTEXT0` before hardware submit.
            if let Err(err) = self.flush_mmu_if_dirty() {
                SUBMIT_ERRORS.fetch_add(1, Ordering::Relaxed);
                eprintln!("[hal-amd] GART flush failed (frame {frame}): {err:?}");
                return None;
            }

            // Submit the pass directly to hardware AMD GPU via CP GFX RB0 PM4 packets!
            let submit_res = if !prepared.is_empty() {
                let cbuf_base = self.cbuf_arena.pa;
                let calls: Vec<AmdDrawCall<'_>> = prepared
                    .iter()
                    .map(|p| AmdDrawCall {
                        vertex_shader: p.vs_stage,
                        fragment_shader: p.ps_stage,
                        draw_mode: DrawMode::Triangles,
                        vertex_count: p.vertex_count,
                        instance_count: p.instance_count,
                        draw_start: p.draw_start,
                        index_buf: p.index_buf,
                        vertex_bufs: &p.vertex_bufs,
                        uniform_buf: p.cbuf_slice.map(|(off, len)| {
                            SqBufRsrc::raw(family, cbuf_base + off as u64, len as u32, 0)
                        }),
                        textures: &p.textures,
                        samplers: &p.samplers,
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
                eprintln!("[hal-amd] hardware submit error (frame {frame}): {err:?}");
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

impl<M: Mmio + Send, D: Mmio + Send, A: GpuAlloc + Send, C: Clock + Send, I: InputPoller> Backend
    for AmdBackend<M, D, A, C, I>
{
    fn info(&self) -> HalInfo {
        let fb = self.scanout.front();
        let kind = if self.dev.profile.is_apu {
            device_kind::INTEGRATED
        } else {
            device_kind::DISCRETE
        };
        let mut info = HalInfo {
            backend: backend_id::AMD,
            dialect: self.shader_dialect,
            flags: info_flags::DIRECT_DISPLAY | info_flags::DISPLAY_CLOCK,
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
            working_set: self.dev.vram_size.max(256 << 20),
            vendor_id: u32::from(PCI_VENDOR_AMD),
            device_kind: kind,
            uniform_align: UNIFORM_ALIGN,
            ..Default::default()
        };
        info.set_device_name(self.dev.profile.name);
        info
    }

    fn submit(&mut self, world: &mut World, session: u32, view: &CmdView) {
        exec::submit(self, world, session, view);
        self.displays.flush(world);
    }

    fn step(&mut self, world: &mut World, session: u32) {
        exec::step_timers(world, session);
        if !world.session(session).is_some_and(hal_pci_window::direct) { return }
        self.service_display();
        self.drain_input(world, session);
        self.windows.step(world, session, DISPLAY_PERIOD_NS);
    }

    fn next_due(&self, world: &World, session: u32) -> Option<u64> {
        self.windows.next_due(world, session)
    }

    fn window_pixels(&mut self, world: &mut World, session: u32, window: Option<Id>) -> Option<Pixels> {
        self.read_window(world.session(session)?, window)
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
