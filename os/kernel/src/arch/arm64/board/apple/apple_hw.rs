//! Apple Silicon bring-up past the early console. Every part is optional: boot carries on with
//! whatever probes succeed and reports the others. All register access goes through [`Regs`],
//! whose guarded loads and stores return an error on a synchronous data abort. Callers must
//! check power before accessing gated blocks: an asynchronous SError or a fabric stall can
//! escape the guard. SErrors stay masked, and every wait is bounded by the generic timer.
//!
//! * SMC telemetry: RTKit endpoint 0x20 behind the ASC mailbox; CPU (`Tp*`) and GPU (`Tg*`)
//!   temperatures, the fan's speed, and restart. Sensors are read-only, and a key the SMC lacks
//!   leaves its reading absent.
use super::super::{mm_heap, mmu::phys_to_virt, timer};
use super::map_device;
use alloc::{format, string::String, vec::Vec};
use apple_rtkit::{rtkit, BufferProvider, Mailbox, MailboxKind, MboxMsg, Rtkit};
use apple_smc::{Smc, SmcKey, SmcLink};
use core::arch::{asm, global_asm};
use core::sync::atomic::{AtomicBool, AtomicI32, AtomicU32, AtomicU64, Ordering};
use makepad_os_apple_core::apple_silicon::{soc_for_chip, AppleSupport, MailboxFamily};
use makepad_os_core::arm64::PteFlags;
use makepad_os_core::drv::{Clock, Mmio};
use makepad_os_core::dtb::{DtbMemRegion, DtbView};
use makepad_os_core::hal::HalError;

pub type Result<T> = core::result::Result<T, &'static str>;

// Synchronous slots of the current EL take the guard; every other slot (and any exception the
// guard does not recognise) continues into the early Apple vectors exactly as before.
global_asm!(
    r#"
    .text
    .balign 2048
    .global mkp_apple_guard_vectors
mkp_apple_guard_vectors:
    .irp slot,0,1,2,3,4,5,6,7,8,9,10,11,12,13,14,15
    .balign 128
    .if (\slot == 0) || (\slot == 4)
    mov x10, #\slot
    b mkp_apple_guard_sync
    .else
    b mkp_apple_vectors + 128 * \slot
    .endif
    .endr
mkp_apple_guard_sync:
    mrs x9, esr_el1
    lsr x9, x9, #26
    cmp x9, #0x25              // data abort taken without a change of EL
    b.ne 1f
    mrs x9, elr_el1
    adr x11, mkp_apple_guard_start
    cmp x9, x11
    b.lo 1f
    adr x11, mkp_apple_guard_end
    cmp x9, x11
    b.hs 1f
    mrs x11, tpidr_el1
    cmp x11, #64
    csel x11, xzr, x11, hs
    adrp x9, {fault}
    add x9, x9, :lo12:{fault}
    mov w10, #1
    str w10, [x9, x11, lsl #2]
    adr x9, mkp_apple_guard_skip
    msr elr_el1, x9
    eret
1:  mov x4, x10
    b mkp_apple_fault
    .global mkp_apple_guard_skip
mkp_apple_guard_skip:
    mov x0, #0
    ret
    .balign 4
    .global mkp_apple_guard_start
mkp_apple_guard_start:
    .global mkp_apple_guard_ld32
mkp_apple_guard_ld32:
    ldr w0, [x0]
    ret
    .global mkp_apple_guard_ld64
mkp_apple_guard_ld64:
    ldr x0, [x0]
    ret
    .global mkp_apple_guard_st32
mkp_apple_guard_st32:
    str w1, [x0]
    dsb sy
    ret
    .global mkp_apple_guard_st64
mkp_apple_guard_st64:
    str x1, [x0]
    dsb sy
    ret
    .global mkp_apple_guard_ld8
mkp_apple_guard_ld8:
    ldrb w0, [x0]
    ret
    .global mkp_apple_guard_ld16
mkp_apple_guard_ld16:
    ldrh w0, [x0]
    ret
    .global mkp_apple_guard_st8
mkp_apple_guard_st8:
    strb w1, [x0]
    dsb sy
    ret
    .global mkp_apple_guard_st16
mkp_apple_guard_st16:
    strh w1, [x0]
    dsb sy
    ret
    .global mkp_apple_guard_end
mkp_apple_guard_end:
"#,
    fault = sym GUARD_FAULT,
);
extern "C" {
    pub(super) static mkp_apple_guard_vectors: u8;
    static mkp_apple_guard_start: u8;
    static mkp_apple_guard_end: u8;
    static mkp_apple_guard_skip: u8;
    fn mkp_apple_guard_ld32(addr: u64) -> u32;
    fn mkp_apple_guard_ld64(addr: u64) -> u64;
    fn mkp_apple_guard_st32(addr: u64, v: u32);
    fn mkp_apple_guard_st64(addr: u64, v: u64);
    fn mkp_apple_guard_ld8(addr: u64) -> u8;
    fn mkp_apple_guard_ld16(addr: u64) -> u16;
    fn mkp_apple_guard_st8(addr: u64, v: u8);
    fn mkp_apple_guard_st16(addr: u64, v: u16);
}
/// Set by the guard when one of the accessors above aborted.
static GUARD_FAULT: [AtomicU32; 64] = [const { AtomicU32::new(0) }; 64];
/// Accesses through the `Mmio` seam (the driver crates) that aborted or left their window.
static SEAM_FAULTS: AtomicU32 = AtomicU32::new(0);

/// Checks if a synchronous data abort at `elr` came from one of our guarded MMIO accessors.
/// Used by `vectors::arm64_trap` once `VBAR_EL1` has switched to `makepad_arm64_vectors`.
pub fn lookup_guard_fixup(elr: u64, esr: u64) -> Option<u64> {
    if (esr >> 26) != 0x25 {
        return None;
    }
    let start = core::ptr::addr_of!(mkp_apple_guard_start) as u64;
    let end = core::ptr::addr_of!(mkp_apple_guard_end) as u64;
    if elr < start || elr >= end {
        return None;
    }
    let slot: usize;
    unsafe { asm!("mrs {}, tpidr_el1", out(reg) slot, options(nomem, nostack, preserves_flags)) };
    GUARD_FAULT.get(slot).unwrap_or(&GUARD_FAULT[0]).store(1, Ordering::SeqCst);
    Some(core::ptr::addr_of!(mkp_apple_guard_skip) as u64)
}

/// Installs the guard. Boot CPU, DAIF masked, before the first probe.
pub fn install_guard() {
    unsafe { asm!("msr vbar_el1, {}", "isb", in(reg) core::ptr::addr_of!(mkp_apple_guard_vectors), options(nostack)) }
}

#[cfg_attr(relax, makepad::allow_effect(indirect_open, reason = "inline asm around one probed access"))]
fn guarded<T>(access: impl FnOnce() -> T) -> Option<T> {
    use makepad_os_core::hal::Arch;
    // Keep local IRQs/FIQs masked across `tpidr_el1` -> `GUARD_FAULT[slot]` -> `access()` so a
    // kernel thread cannot be preempted or migrated mid-access; synchronous data aborts still
    // trap to `lookup_guard_fixup` / `mkp_apple_guard_sync` with DAIF.I/F set.
    let saved = super::super::Arm64::disable_irqs();
    let slot: usize;
    unsafe { asm!("mrs {}, tpidr_el1", out(reg) slot, options(nomem, nostack, preserves_flags)) };
    let fault = GUARD_FAULT.get(slot).unwrap_or(&GUARD_FAULT[0]);
    fault.store(0, Ordering::SeqCst);
    let v = access();
    let ok = fault.load(Ordering::SeqCst) == 0;
    super::super::Arm64::restore_irqs(saved);
    ok.then_some(v)
}

/// One mapped register (or SRAM) window.
#[derive(Clone, Copy)]
pub struct Regs { va: u64, len: u32 }
impl Regs {
    pub fn map(base: u64, len: u32) -> Result<Self> {
        Self::map_flags(base, len, PteFlags::DeviceMmio)
    }
    pub fn map_flags(base: u64, len: u32, flags: PteFlags) -> Result<Self> {
        if base == 0 || base & 3 != 0 {
            return Err("invalid register window");
        }
        let va = map_device(DtbMemRegion { base, size: u64::from(len) }, flags).ok_or("device window full")?;
        Ok(Self { va, len })
    }
    pub(in crate::arch::arm64) const fn va(self) -> u64 { self.va }
    pub const fn len(self) -> u32 { self.len }
    pub(in crate::arch::arm64) const fn from_va(va: u64, len: u32) -> Self { Self { va, len } }
    pub fn sub(self, off: u32, len: u32) -> Self { Self { va: self.va + u64::from(off), len: len.min(self.len.saturating_sub(off)) } }
    fn at(self, off: u32, width: u32) -> Option<u64> {
        (off % width == 0 && off.checked_add(width)? <= self.len).then(|| self.va + u64::from(off))
    }
    pub fn read(self, off: u32) -> Result<u32> {
        let a = self.at(off, 4).ok_or("register outside its window")?;
        guarded(|| unsafe { mkp_apple_guard_ld32(a) }).ok_or("MMIO read aborted")
    }
    pub fn write(self, off: u32, v: u32) -> Result<()> {
        let a = self.at(off, 4).ok_or("register outside its window")?;
        guarded(|| unsafe { mkp_apple_guard_st32(a, v) }).ok_or("MMIO write aborted")
    }
    pub fn read64(self, off: u32) -> Result<u64> {
        let a = self.at(off, 8).ok_or("register outside its window")?;
        guarded(|| unsafe { mkp_apple_guard_ld64(a) }).ok_or("MMIO read64 aborted")
    }
    pub fn write64(self, off: u32, v: u64) -> Result<()> {
        let a = self.at(off, 8).ok_or("register outside its window")?;
        guarded(|| unsafe { mkp_apple_guard_st64(a, v) }).ok_or("MMIO write64 aborted")
    }
    pub fn update(self, off: u32, mask: u32, v: u32) -> Result<()> { self.write(off, (self.read(off)? & !mask) | v) }
    /// Polls until `reg & mask == value`, for at most 50 ms.
    pub fn wait(self, off: u32, mask: u32, value: u32, error: &'static str) -> Result<u32> {
        self.wait_ms(off, mask, value, 50, error)
    }
    pub fn wait_ms(self, off: u32, mask: u32, value: u32, ms: u64, error: &'static str) -> Result<u32> {
        let budget = u32::try_from(ms.saturating_mul(100_000)).unwrap_or(u32::MAX);
        makepad_os_core::safe_hw::poll_bounded(
            timer::monotonic_ns, ms.saturating_mul(1_000_000), budget,
            || Ok(match self.read(off) {
                Ok(v) if v & mask != value => None,
                result => Some(result),
            }),
            core::hint::spin_loop,
        ).map_err(|_| error)?
    }
}
fn seam<T>(v: Option<T>, failed: T) -> T { v.unwrap_or_else(|| { SEAM_FAULTS.fetch_add(1, Ordering::Relaxed); failed }) }
/// The driver crates' seam. A failed access counts in `SEAM_FAULTS` and reads all ones, which
/// the mailbox sees as "full and empty": its own timeouts then end the operation.
impl Mmio for Regs {
    // Byte and half-word registers (the Realtek NICs' CHIP_CMD, CFG9346, TX_POLL, CPLUS_CMD) are
    // accessed at their own width, guarded like the rest.
    fn r8(&self, off: u32) -> u8 { seam(self.at(off, 1).and_then(|a| guarded(|| unsafe { mkp_apple_guard_ld8(a) })), u8::MAX) }
    fn r16(&self, off: u32) -> u16 { seam(self.at(off, 2).and_then(|a| guarded(|| unsafe { mkp_apple_guard_ld16(a) })), u16::MAX) }
    fn r32(&self, off: u32) -> u32 { seam(self.read(off).ok(), u32::MAX) }
    fn w8(&self, off: u32, v: u8) { seam(self.at(off, 1).and_then(|a| guarded(|| unsafe { mkp_apple_guard_st8(a, v) })), ()) }
    fn w16(&self, off: u32, v: u16) { seam(self.at(off, 2).and_then(|a| guarded(|| unsafe { mkp_apple_guard_st16(a, v) })), ()) }
    fn w32(&self, off: u32, v: u32) { seam(self.write(off, v).ok(), ()) }
    // Mailbox FIFOs take one 64-bit access per message word.
    fn r64(&self, off: u32) -> u64 { seam(self.read64(off).ok(), u64::MAX) }
    fn w64(&self, off: u32, v: u64) { seam(self.write64(off, v).ok(), ()) }
}

#[derive(Clone, Copy)]
pub struct TimerClock;
impl Clock for TimerClock {
    fn now_ns(&self) -> u64 { timer::monotonic_ns() }
    fn wait(&self, ns: u64) { timer::delay_us(ns.div_ceil(1000)) }
}

/// Sample the always-on PMGR register without requesting a power transition.
pub fn pmgr_state(ps_reg_pa: u64) -> Result<u32> {
    Regs::map(ps_reg_pa, 4)?.read(0)
}

pub fn serror_pending() -> bool {
    let v: u64;
    // Complete preceding accesses before sampling the masked asynchronous exception state.
    unsafe { asm!("dsb sy", "isb", "mrs {}, isr_el1", out(reg) v, options(nostack, preserves_flags)) }
    v & (1 << 8) != 0
}

/// Powers a PMGR domain on through its power-state register (as stage-1 does): history bits
/// left intact, target state 0xf, then the actual state (bits 7:4) awaited for 50 ms. A domain
/// firmware inhibited stays as it is.
pub fn pmgr_power_on(ps_reg_pa: u64) -> Result<()> {
    let r = Regs::map(ps_reg_pa, 4)?;
    let v = r.read(0)?;
    if v & ((1 << 31) | (3 << 10)) != 0 {
        return Err("power domain inhibited");
    }
    if v & ((1 << 28) | 0xff) == 0xff {
        return Ok(());
    }
    r.write(0, (v & !((1 << 28) | 0x30f)) | 0xf)?;
    r.wait(0, 0xf0, 0xf0, "PMGR power-on timeout").map(|_| ())
}

/// Cleans a read-only mapping to the point of coherency before the MMU is disabled.
pub fn dcache_clean_range(va: u64, len: usize) {
    if len == 0 { return; }
    let Some(end) = va.checked_add(len as u64) else { return };
    unsafe {
        let ctr: u64;
        asm!("mrs {}, ctr_el0", out(reg) ctr, options(nomem, nostack));
        let line = 4u64 << ((ctr >> 16) & 15);
        for at in ((va & !(line - 1))..end).step_by(line as usize) {
            asm!("dc cvac, {}", in(reg) at, options(nostack));
        }
        asm!("dsb sy", options(nostack));
    }
}

/// Cleans and invalidates `[va, va + len)` to the point of coherency.
pub fn dma_sync(va: u64, len: usize) {
    let ctr: u64;
    unsafe { asm!("mrs {}, ctr_el0", out(reg) ctr, options(nomem, nostack)) };
    let line = 4u64 << ((ctr >> 16) & 15);
    for at in ((va & !(line - 1))..va + len as u64).step_by(line as usize) {
        unsafe { asm!("dc civac, {}", in(reg) at, options(nostack)) };
    }
    unsafe { asm!("dsb sy", options(nostack)) };
}

// --- the kernel log, mirrored to USB ----------------------------------------------------------
static LOG: makepad_os_apple_core::apple_log::LogRing<{ 64 * 1024 }> =
    makepad_os_apple_core::apple_log::LogRing::new();

/// Pieces of text appended by [`log`], for `apple-house` to see one that came during its pass.
static LOG_APPENDS: AtomicU32 = AtomicU32::new(0);
/// `apple-house` sleeps with a terminal open: new text has to wake it.
static CONSOLE_TX_ARMED: AtomicBool = AtomicBool::new(false);

pub fn log(bytes: &[u8]) {
    LOG.append(bytes);
    LOG_APPENDS.fetch_add(1, Ordering::SeqCst);
    if CONSOLE_TX_ARMED.load(Ordering::SeqCst) { wake_console(); }
}

pub(super) fn log_appends() -> u32 { LOG_APPENDS.load(Ordering::SeqCst) }

/// Whether text wakes `apple-house`. Look at [`log_appends`] after arming.
pub(super) fn arm_console_tx(on: bool) { CONSOLE_TX_ARMED.store(on, Ordering::SeqCst); }

/// The wake takes the scheduler's lock, which an interrupt handler or a holder of it, both with
/// interrupts masked, must not. Their text waits for the next that may, or for the next second.
#[cold]
fn wake_console() {
    use super::super::sched_arm64;
    let daif: u64;
    // SAFETY: reads the interrupt mask.
    unsafe { asm!("mrs {}, daif", out(reg) daif, options(nomem, nostack, preserves_flags)) }
    if daif & (3 << 6) != 0 || sched_arm64::thread_current() == 0 || sched_arm64::thread_is_rt() != 0 { return; }
    if CONSOLE_TX_ARMED.swap(false, Ordering::SeqCst) { super::apple_jit::wake_house(); }
}

pub(super) fn log_fatal(bytes: &[u8]) -> usize {
    LOG.append(bytes)
}

/// Writes telemetry directly to the ring without allocating or painting the framebuffer.
pub(super) struct LogWriter;
impl core::fmt::Write for LogWriter {
    fn write_str(&mut self, s: &str) -> core::fmt::Result {
        log(s.as_bytes());
        Ok(())
    }
}

/// Each USB session has its own cursor. Finish with a short packet to complete a host read.
pub(super) fn log_copy_from(pos: usize, out: &mut [u8], mps: usize) -> (usize, usize) {
    LOG.copy_from(pos, out, mps)
}

/// The newest `max` bytes of the log, oldest first, handed to `sink` in pieces. Bytes a writer
/// reserved and never published (one stopped mid-append) are skipped, so the text after them
/// still arrives. Lock-free and allocation-free: the fatal path uses it.
pub(super) fn log_tail(max: usize, mut sink: impl FnMut(&[u8])) {
    let mut piece = [0u8; 512];
    let (_, end) = LOG.copy_from(usize::MAX, &mut [], 1);
    let mut pos = end.saturating_sub(max);
    while pos < end {
        let want = (end - pos).min(piece.len());
        let (n, next) = LOG.copy_from(pos, &mut piece[..want], 1);
        if n != 0 {
            sink(&piece[..n]);
            pos = next;
        } else {
            pos = next + 1;
        }
    }
}

// Boot-wide kexec interlocks survive a driver handle being dropped after a failed probe.
static DMA_OWNERS: AtomicU32 = AtomicU32::new(0);
pub const DMA_OWNER_SMC: u32 = 1 << 0;
pub const DMA_OWNER_DCP: u32 = 1 << 1;
pub const DMA_OWNER_SERROR: u32 = 1 << 2;
pub const DMA_OWNER_PCIE: u32 = 1 << 3;
/// The AGX firmware and GPU reach RAM through the UAT, which no DART bounds.
pub const DMA_OWNER_GPU: u32 = 1 << 4;
/// ANS2/ANS3 NVMe SART DMA region: cleared once `AnsStore::shutdown` removes the SART slot.
pub const DMA_OWNER_ANS: u32 = 1 << 5;
/// PMP RTKit coprocessor (`no-shutdown`) is active and owns `dart-pmp` DMA buffers.
#[cfg(feature = "video-selftest")]
pub const DMA_OWNER_PMP: u32 = 1 << 6;
/// AVE firmware or the encoding DARTs did not acknowledge a stop.
pub const DMA_OWNER_VIDEO: u32 = 1 << 7;
/// AVD failed to drain or detach during startup, independent of AVE.
pub const DMA_OWNER_AVD: u32 = 1 << 8;
pub fn mark_dma_owner(bit: u32) { DMA_OWNERS.fetch_or(bit, Ordering::Release); }
pub fn clear_dma_owner(bit: u32) { DMA_OWNERS.fetch_and(!bit, Ordering::Release); }
pub fn dma_owners_outstanding() -> u32 { DMA_OWNERS.load(Ordering::Acquire) }
pub fn smc_has_unquiesced_buffers() -> bool { dma_owners_outstanding() & DMA_OWNER_SMC != 0 }

// --- SMC -----------------------------------------------------------------------------------------
const SMC_EP: u8 = rtkit::EP_APP_START;
/// The ASC block's mailbox, from the start of the SMC's first register range.
const ASC_MAILBOX: u32 = 0x8000;

/// The SMC has no DART: a buffer it asks the AP for is physical memory.
struct HeapBuffers { allocated: usize }
impl BufferProvider for HeapBuffers {
    fn alloc_buffer(&mut self, _ep: u8, bytes: usize) -> core::result::Result<u64, HalError> {
        let order = mm_heap::order_for(bytes, 16384);
        let pa = mm_heap::alloc_frames(order).ok_or(HalError::OutOfMemory)?;
        mark_dma_owner(DMA_OWNER_SMC);
        self.allocated += 1;
        let va = phys_to_virt(pa);
        let len = mm_heap::PAGE << order;
        // The entire buddy allocation is ours and mapped through the kernel's direct map.
        unsafe { core::ptr::write_bytes(va as *mut u8, 0, len) };
        dma_sync(va, len);
        Ok(pa)
    }
}

struct SmcPort {
    kit: Rtkit<Regs, HeapBuffers, TimerClock>,
    ranges: Vec<DtbMemRegion>,
    shmem: Option<Regs>,
    read_only: bool,
}
impl SmcLink for SmcPort {
    fn send(&mut self, msg: u64) -> core::result::Result<(), HalError> {
        if self.read_only && (msg & 0xff) == apple_smc::smc::SMC_WRITE_KEY {
            return Err(HalError::Unsupported);
        }
        self.kit.send(SMC_EP, msg).map_err(|_| HalError::Io)
    }
    fn recv(&mut self) -> Option<u64> { self.kit.recv(SMC_EP).ok().flatten() }
    /// The shared buffer is normally in the SMC's SRAM, one of its DT ranges.
    fn map_shmem(&mut self, addr: u64) -> core::result::Result<(), HalError> {
        let len = self
            .ranges
            .iter()
            .find(|r| addr >= r.base && addr < r.base + r.size)
            .map_or(0x4000, |r| (r.base + r.size - addr).min(0x4000) as u32);
        self.shmem = Some(Regs::map(addr, len).map_err(|_| HalError::InvalidArg)?);
        Ok(())
    }
    fn shmem_read(&self, off: usize, dst: &mut [u8]) {
        for (i, b) in dst.iter_mut().enumerate() {
            // The SMC's SRAM takes whole words only.
            let at = (off + i) as u32;
            *b = self.shmem.map_or(0, |s| (s.r32(at & !3) >> (8 * (at & 3))) as u8);
        }
    }
    fn shmem_write(&mut self, off: usize, src: &[u8]) {
        if self.read_only { return; }
        let Some(s) = self.shmem else { return };
        for (k, chunk) in src.chunks(4).enumerate() {
            let at = (off + 4 * k) as u32;
            let mut word = s.read(at).unwrap_or(0).to_le_bytes();
            word[..chunk.len()].copy_from_slice(chunk);
            let _ = s.write(at, u32::from_le_bytes(word));
        }
    }
}

static SMC_TEMP_MC: AtomicI32 = AtomicI32::new(i32::MIN);
static SMC_CPU_MC: AtomicI32 = AtomicI32::new(i32::MIN);
static SMC_GPU_MC: AtomicI32 = AtomicI32::new(i32::MIN);
static SMC_FAN_RPM: AtomicU32 = AtomicU32::new(0);
static SMC_READ_NS: AtomicU64 = AtomicU64::new(0);

/// The last `refresh`'s hottest sensor (`i32::MIN`: none), first fan (0: none) and when it ran.
pub fn smc_readings() -> (i32, u32, u64) {
    (SMC_TEMP_MC.load(Ordering::Relaxed), SMC_FAN_RPM.load(Ordering::Relaxed), SMC_READ_NS.load(Ordering::Relaxed))
}

/// The SMC stopped answering: its last readings are no longer the machine's.
pub fn forget_smc_readings() {
    SMC_TEMP_MC.store(i32::MIN, Ordering::Relaxed);
    SMC_CPU_MC.store(i32::MIN, Ordering::Relaxed);
    SMC_GPU_MC.store(i32::MIN, Ordering::Relaxed);
    SMC_FAN_RPM.store(0, Ordering::Relaxed);
    SMC_READ_NS.store(0, Ordering::Relaxed);
}

/// The last `refresh`'s sensors in m°C (`i32::MIN`: none), the first fan in RPM (0: none)
/// and when they were read (0: never or forgotten). Lock-free, so fault paths may print it.
#[derive(Clone, Copy)]
pub struct SmcThermal { pub hottest_mc: i32, pub cpu_mc: i32, pub gpu_mc: i32, pub fan_rpm: u32, pub read_ns: u64 }

pub fn smc_thermal() -> SmcThermal {
    SmcThermal {
        hottest_mc: SMC_TEMP_MC.load(Ordering::Relaxed),
        cpu_mc: SMC_CPU_MC.load(Ordering::Relaxed),
        gpu_mc: SMC_GPU_MC.load(Ordering::Relaxed),
        fan_rpm: SMC_FAN_RPM.load(Ordering::Relaxed),
        read_ns: SMC_READ_NS.load(Ordering::Relaxed),
    }
}

struct MilliC(i32);
impl core::fmt::Display for MilliC {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        if self.0 == i32::MIN { return f.write_str("n/a"); }
        let sign = if self.0 < 0 { "-" } else { "" };
        let a = self.0.unsigned_abs();
        write!(f, "{sign}{}.{}C", a / 1000, a % 1000 / 100)
    }
}

impl core::fmt::Display for SmcThermal {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        if self.read_ns == 0 { return f.write_str("thermal n/a (no SMC readings)"); }
        let age = timer::monotonic_ns().saturating_sub(self.read_ns) / 1_000_000_000;
        write!(f, "thermal die {} cpu {} gpu {}", MilliC(self.hottest_mc), MilliC(self.cpu_mc), MilliC(self.gpu_mc))?;
        match self.fan_rpm {
            0 => f.write_str(" fan n/a")?,
            rpm => write!(f, " fan {rpm} rpm")?,
        }
        write!(f, " (read {age}s ago)")
    }
}

/// A die temperature step, in m°C, that earns a log line.
const THERMAL_STEP_MC: i32 = 4_000;
/// At and above this die temperature every few samples log, however steady.
const THERMAL_WARN_MC: i32 = 90_000;
const THERMAL_WARN_EVERY_S: u64 = 16;
const THERMAL_SAMPLE_EVERY_S: u64 = 60;

/// Decides which SMC samples reach the serial log: the first, a step of
/// [`THERMAL_STEP_MC`], repeats while hot, and a slow heartbeat.
pub struct ThermalLog { logged_mc: i32, logged_s: u64, warned_s: u64 }
impl ThermalLog {
    pub const fn new() -> Self { Self { logged_mc: i32::MIN, logged_s: 0, warned_s: 0 } }

    /// Call after each refresh with the monotonic second.
    pub fn note(&mut self, sec: u64, log: &mut dyn core::fmt::Write) {
        let t = smc_thermal();
        if t.hottest_mc == i32::MIN { return; }
        let hot = t.hottest_mc >= THERMAL_WARN_MC;
        let why = if self.logged_mc == i32::MIN { "first" }
            else if (t.hottest_mc - self.logged_mc).abs() >= THERMAL_STEP_MC { "change" }
            else if hot && sec.saturating_sub(self.warned_s) >= THERMAL_WARN_EVERY_S { "HOT" }
            else if sec.saturating_sub(self.logged_s) >= THERMAL_SAMPLE_EVERY_S { "sample" }
            else { return };
        if hot { self.warned_s = sec; }
        self.logged_mc = t.hottest_mc;
        self.logged_s = sec;
        let _ = writeln!(log, "[smc] {why}: {t}");
    }
}

pub struct SmcTelemetry {
    smc: Smc<SmcPort, TimerClock>,
    read_only: bool,
    keys: Vec<SmcKey>,
    pub fans: u8, pub temps: Vec<(SmcKey, i64)>, pub fan_rpm: Option<u32>,
}
impl SmcTelemetry {
    /// Wakes the SMC's RTKit, starts endpoint 0x20 and finds its temperature keys.
    pub fn probe(dtb: &DtbView, chip: u16, log: &mut dyn core::fmt::Write) -> core::result::Result<Self, String> {
        let node = dtb.find_by_compatible("apple,smc").filter(|n| n.is_enabled()).ok_or("no SMC node")?;
        let support = AppleSupport::for_chip(chip).smc;
        if !support.allows_probe() { return Err(format!("SMC unproven on t{chip:04x}")); }
        let read_only = !support.allows_writes();
        let kind = node.prop("compatible").and_then(|p| p.strings().find_map(MailboxKind::from_compatible))
            .or_else(|| soc_for_chip(chip)?.mailbox.map(|m| match m {
                MailboxFamily::AscV4 => MailboxKind::AscV4,
                MailboxFamily::AscV6 => MailboxKind::AscV6,
                MailboxFamily::M3 => MailboxKind::M3,
            }))
            .ok_or("unknown SMC mailbox layout")?;
        let ranges: Vec<_> = (0..4).map_while(|i| node.reg(i)).map(|(base, size)| DtbMemRegion { base, size }).collect();
        let asc_base = ranges.first().ok_or("SMC has no registers")?.base;
        let asc = Regs::map(asc_base, ASC_MAILBOX + 0x4000)?;
        let mbox = asc.sub(ASC_MAILBOX, 0x4000);
        let control = asc.read(apple_rtkit::mailbox::ASC_CPU_CONTROL)?;
        let mailbox = Mailbox::new(mbox, kind);
        if kind == MailboxKind::AscV6 { mailbox.enable_outbox(); }
        let regs = kind.regs();
        let _ = writeln!(
            log,
            "[smc] ASC {asc_base:#x} ({kind:?}): CPU_CONTROL {control:#x}, mailbox A2I {:#x} I2A {:#x}",
            mbox.read(regs.a2i_control)?,
            mbox.read(regs.i2a_control)?
        );
        let mut queued_hello = None;
        for _ in 0..64 {
            let Some(msg) = mailbox.recv() else { break };
            if msg.ep == rtkit::EP_MGMT && rtkit::mgmt_type(msg.data) == rtkit::MGMT_HELLO {
                queued_hello = Some(msg.data);
                break;
            }
        }
        let mut wake_sent = false;
        let cpu_control = if control & apple_rtkit::mailbox::ASC_CPU_CONTROL_RUN != 0 {
            if queued_hello.is_none() {
                let wake = MboxMsg::new(rtkit::EP_MGMT, rtkit::pwr_state(rtkit::MGMT_IOP_PWR_STATE, rtkit::PWR_INIT));
                if !mailbox.try_send(wake) { return Err("SMC mailbox full".into()); }
                wake_sent = true;
            }
            None
        } else {
            queued_hello = None;
            Some(asc.sub(0, 0x4000))
        };
        let mut kit = Rtkit::new(mbox, kind, cpu_control, HeapBuffers { allocated: 0 }, TimerClock);
        if wake_sent || (kind == MailboxKind::AscV6 && queued_hello.is_some()) {
            kit.set_iop_wake_sent();
        }
        let smc = Smc::new(SmcPort { kit, ranges, shmem: None, read_only }, TimerClock);
        let mut t = Self { smc, read_only, keys: Vec::new(), fans: 0, temps: Vec::new(), fan_rpm: None };
        if let Err(e) = t.initialize(queued_hello, log) {
            if t.has_host_buffers() {
                if let Err(qe) = t.quiesce() {
                    let _ = writeln!(log, "[smc] quiesce after probe error failed: {qe}");
                }
            }
            return Err(e);
        }
        Ok(t)
    }

    fn initialize(&mut self, hello: Option<u64>, log: &mut dyn core::fmt::Write) -> core::result::Result<(), String> {
        let kit = &mut self.smc.link_mut().kit;
        let boot = match hello {
            Some(data) => kit.boot_with_hello(data),
            None => kit.boot(),
        };
        if let Err(e) = boot {
            let mb = kit.mailbox();
            let regs = mb.regs();
            let _ = writeln!(log, "[smc] boot fail: state={:?} ver={} iop={:#x} ap={:#x} A2I={:#x} I2A={:#x}",
                kit.state(), kit.version(), kit.iop_power(), kit.ap_power(),
                mb.mmio().r32(regs.a2i_control), mb.mmio().r32(regs.i2a_control));
            for (i, &(tx, ep, data)) in kit.trace().iter().enumerate() {
                let dir = if tx { "TX" } else { "RX" };
                let _ = writeln!(log, "[smc] trace #{i}: {dir} ep={ep:#x} data={data:#018x}");
            }
            if kit.state() == apple_rtkit::BootState::Crashed {
                if let Some((iova, bytes)) = kit.crashlog_buf() {
                    if self.smc.link().ranges.iter().any(|r| iova >= r.base && iova < r.base + r.size) {
                        let len = (bytes.min(512) & !3).max(4) as u32;
                        if let Ok(buf) = Regs::map(iova, len) {
                            let _ = write!(log, "[smc] crashlog hdr:");
                            for off in (0..len.min(32)).step_by(4) { let _ = write!(log, " {:#010x}", buf.r32(off)); }
                            let _ = writeln!(log);
                            let mut ascii = String::new();
                            for off in (0..len).step_by(4) {
                                for b in buf.r32(off).to_le_bytes() {
                                    if (0x20..=0x7e).contains(&b) { ascii.push(b as char); }
                                }
                            }
                            if !ascii.is_empty() { let _ = writeln!(log, "[smc] crashlog ascii: {ascii}"); }
                        }
                    }
                }
            }
            return Err(format!("RTKit boot: {e:?}"));
        }
        kit.start_endpoint(SMC_EP).map_err(|e| format!("start endpoint: {e:?}"))?;
        let _ = writeln!(log, "[smc] RTKit v{} up, endpoint {SMC_EP:#x} started", kit.version());
        let shmem = self.smc.init().map_err(|e| format!("SMC init: {e:?}"))?;
        let count = self.smc.key_count().map_err(|e| format!("#KEY: {e:?}"))?;
        // The key table is sorted: scan up to the end of the T keys, keep the first few. A
        // count read in the wrong byte order ends at the first index the SMC refuses.
        let (mut cpu, mut gpu) = (0, 0);
        for i in 0..count {
            let Ok(k) = self.smc.key_by_index(i) else { break };
            let [c0, c1, ..] = k.bytes();
            if c0 > b'T' {
                break;
            }
            if (c0, c1) == (b'T', b'p') && cpu < 4 || (c0, c1) == (b'T', b'g') && gpu < 2 {
                *(if c1 == b'p' { &mut cpu } else { &mut gpu }) += 1;
                self.keys.push(k);
            }
        }
        self.fans = self.smc.fan_count().unwrap_or(0);
        self.refresh()?;
        let _ = writeln!(log, "[smc] shmem {shmem:#x}, {count} keys, {} temperature keys, {} fan(s), host_bufs={}",
            self.keys.len(), self.fans, self.smc.link().kit.buffers().allocated);
        if let Some(rpm) = self.fan_rpm { let _ = writeln!(log, "[smc] fan0 {rpm} rpm"); }
        Ok(())
    }

    /// Rereads the temperatures and the first fan.
    pub fn refresh(&mut self) -> Result<()> {
        self.temps.clear();
        for &k in &self.keys {
            match self.smc.read_milli(k) {
                Ok(v) => self.temps.push((k, v)),
                Err(e) => smc_link(e)?,
            }
        }
        self.fan_rpm = None;
        if self.fans > 0 {
            match self.smc.fan_rpm(0) {
                Ok(rpm) => self.fan_rpm = Some(rpm),
                Err(e) => smc_link(e)?,
            }
        }
        let hottest = |prefix: Option<&[u8; 2]>| self.temps.iter()
            .filter(|(k, _)| prefix.is_none_or(|p| k.starts_with(p)))
            .map(|&(_, v)| v).max().and_then(|v| i32::try_from(v).ok()).unwrap_or(i32::MIN);
        SMC_TEMP_MC.store(hottest(None), Ordering::Relaxed);
        SMC_CPU_MC.store(hottest(Some(b"Tp")), Ordering::Relaxed);
        SMC_GPU_MC.store(hottest(Some(b"Tg")), Ordering::Relaxed);
        SMC_FAN_RPM.store(self.fan_rpm.unwrap_or(0), Ordering::Relaxed);
        SMC_READ_NS.store(timer::monotonic_ns().max(1), Ordering::Relaxed);
        Ok(())
    }

    pub fn has_host_buffers(&self) -> bool { self.smc.link().kit.buffers().allocated > 0 }

    pub fn quiesce(&mut self) -> Result<()> {
        self.smc.link_mut().kit.quiesce().map_err(|_| "SMC RTKit quiesce failed")?;
        clear_dma_owner(DMA_OWNER_SMC);
        Ok(())
    }

    pub fn restart(&mut self) -> Result<()> {
        if self.read_only { return Err("SMC writes not proven on this chip"); }
        self.smc.restart().map_err(|_| "SMC refused restart")
    }
}

/// Tells a key this SMC refuses, which only leaves its reading out, from an SMC that is gone.
fn smc_link(e: apple_smc::SmcError) -> Result<()> {
    match e {
        apple_smc::SmcError::Timeout => Err("SMC stopped answering"),
        apple_smc::SmcError::Link(_) | apple_smc::SmcError::NotInitialized => Err("SMC link is down"),
        _ => Ok(()),
    }
}

/// Register accesses the driver crates made that aborted or left their window.
pub fn seam_faults() -> u32 { SEAM_FAULTS.load(Ordering::Relaxed) }
