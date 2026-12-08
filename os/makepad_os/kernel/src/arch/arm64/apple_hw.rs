//! Apple Silicon bring-up past the early console. Every part is optional: boot carries on with
//! whatever probes succeed and reports the others. All register access goes through [`Regs`],
//! whose loads and stores are guarded leaf functions: a synchronous external abort from a block
//! that is powered down or described differently (a new SoC or firmware) comes back as an
//! error instead of stopping the CPU. SErrors stay masked, and every wait is bounded by the
//! generic timer.
//!
//! * SMC telemetry: RTKit endpoint 0x20 behind the ASC mailbox; CPU (`Tp*`) and GPU (`Tg*`)
//!   temperatures, the fan's speed, and restart.
//! * The USB-C console: the DWC3 in device mode behind its DART (one stream, one 64 KiB slab),
//!   enumerating as CDC-ACM `MAKEPAD1`. It mirrors the kernel log while a terminal holds DTR
//!   and answers the host tools' OTA `Ping` and `Reboot` frames.
//!
//! Cost: an SMC refresh is two mailbox round trips per key; the USB pump drains its event ring
//! once per tick.
use super::super::{mm_heap, mmu::phys_to_virt, timer, RacyCell};
use super::map_device;
use alloc::{format, string::String, vec::Vec};
use apple_dart::dart::{decode_fault, DartFault};
use apple_rtkit::{rtkit, BufferProvider, Mailbox, MailboxKind, MboxMsg, Rtkit};
use apple_smc::{Smc, SmcKey, SmcLink};
use core::arch::{asm, global_asm};
use core::sync::atomic::{AtomicU32, Ordering};
use makepad_os_core::apple_dart::{self as dart, DartTables, BOUNCE_IOVA, DMA_SLAB_BYTES, EVENT_RING_IOVA, TRB_RING_IOVA};
use makepad_os_core::apple_dwc3::{self as usb, ControlBuffer, DepCommand, Dwc3Event, Ep0, GadgetOp, Trb, TrbKind, Usb2Speed};
use makepad_os_core::arm64::PteFlags;
use makepad_os_core::drv::{Clock, Mmio};
use makepad_os_core::dtb::{DtbMemRegion, DtbView};
use makepad_os_core::hal::HalError;
use makepad_os_core::ota::{OtaAck, OtaStatus, OtaStreamParser, ParseStep, PushKind, OTA_FLAG_EXPECT_ACK};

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
    adr x10, mkp_apple_guard_start
    cmp x9, x10
    b.lo 1f
    adr x10, mkp_apple_guard_end
    cmp x9, x10
    b.hs 1f
    adrp x9, {fault}
    add x9, x9, :lo12:{fault}
    mov w10, #1
    str w10, [x9]
    adr x9, mkp_apple_guard_skip
    msr elr_el1, x9
    eret
1:  b mkp_apple_vectors
mkp_apple_guard_skip:
    mov x0, #0
    ret
    .balign 4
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
mkp_apple_guard_end:
"#,
    fault = sym GUARD_FAULT,
);
extern "C" {
    static mkp_apple_guard_vectors: u8;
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
static GUARD_FAULT: AtomicU32 = AtomicU32::new(0);
/// Accesses through the `Mmio` seam (the driver crates) that aborted or left their window.
static SEAM_FAULTS: AtomicU32 = AtomicU32::new(0);

/// Installs the guard. Boot CPU, DAIF masked, before the first probe.
pub fn install_guard() {
    unsafe { asm!("msr vbar_el1, {}", "isb", in(reg) core::ptr::addr_of!(mkp_apple_guard_vectors), options(nostack)) }
}

fn guarded<T>(access: impl FnOnce() -> T) -> Option<T> {
    GUARD_FAULT.store(0, Ordering::SeqCst);
    let v = access();
    (GUARD_FAULT.load(Ordering::SeqCst) == 0).then_some(v)
}

/// One mapped register (or SRAM) window.
#[derive(Clone, Copy)]
pub struct Regs { va: u64, len: u32 }
impl Regs {
    pub fn map(base: u64, len: u32) -> Result<Self> {
        if base == 0 || base & 3 != 0 {
            return Err("invalid register window");
        }
        let va = map_device(DtbMemRegion { base, size: u64::from(len) }, PteFlags::DeviceMmio).ok_or("device window full")?;
        Ok(Self { va, len })
    }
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
    pub fn update(self, off: u32, mask: u32, v: u32) -> Result<()> { self.write(off, (self.read(off)? & !mask) | v) }
    /// Polls until `reg & mask == value`, for at most 50 ms.
    pub fn wait(self, off: u32, mask: u32, value: u32, error: &'static str) -> Result<u32> {
        let start = timer::counter();
        loop {
            let v = self.read(off)?;
            if v & mask == value {
                return Ok(v);
            }
            if timer::counter().wrapping_sub(start) >= timer::freq_hz() / 20 {
                return Err(error);
            }
        }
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
    fn r64(&self, off: u32) -> u64 { seam(self.at(off, 8).and_then(|a| guarded(|| unsafe { mkp_apple_guard_ld64(a) })), u64::MAX) }
    fn w64(&self, off: u32, v: u64) { seam(self.at(off, 8).and_then(|a| guarded(|| unsafe { mkp_apple_guard_st64(a, v) })), ()) }
}

#[derive(Clone, Copy)]
pub struct TimerClock;
impl Clock for TimerClock {
    fn now_ns(&self) -> u64 { timer::monotonic_ns() }
    fn wait(&self, ns: u64) { timer::delay_us(ns.div_ceil(1000)) }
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
    if v & 0xff == 0xff {
        return Ok(());
    }
    r.write(0, (v & !((1 << 28) | 0x30f)) | 0xf)?;
    r.wait(0, 0xf0, 0xf0, "PMGR power-on timeout").map(|_| ())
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
const LOG_BYTES: usize = 64 * 1024;
struct LogRing { buf: [u8; LOG_BYTES], head: usize, len: usize }
static LOG: RacyCell<LogRing> = RacyCell::new(LogRing { buf: [0; LOG_BYTES], head: 0, len: 0 });

/// Keeps console text for the USB terminal. While none is open the oldest bytes give way.
pub fn log(bytes: &[u8]) {
    // SAFETY: the boot CPU alone, never from an exception.
    let r = unsafe { &mut *LOG.get() };
    for &b in bytes {
        r.buf[(r.head + r.len) % LOG_BYTES] = b;
        if r.len == LOG_BYTES {
            r.head = (r.head + 1) % LOG_BYTES;
        } else {
            r.len += 1;
        }
    }
}
/// Moves the oldest log bytes to `out`, never a multiple of `packet` of them: a short last
/// packet ends the host's read without a zero-length packet.
fn log_take(out: &mut [u8], packet: usize) -> usize {
    let r = unsafe { &mut *LOG.get() };
    let mut n = out.len().min(r.len).min(LOG_BYTES - r.head);
    n -= usize::from(n % packet == 0 && n != 0);
    out[..n].copy_from_slice(&r.buf[r.head..r.head + n]);
    r.head = (r.head + n) % LOG_BYTES;
    r.len -= n;
    n
}

// --- SMC -----------------------------------------------------------------------------------------
const SMC_EP: u8 = rtkit::EP_APP_START;
/// The ASC block's mailbox, from the start of the SMC's first register range.
const ASC_MAILBOX: u32 = 0x8000;

/// The SMC has no DART: a buffer it asks the AP for is physical memory.
struct HeapBuffers;
impl BufferProvider for HeapBuffers {
    fn alloc_buffer(&mut self, _ep: u8, bytes: usize) -> core::result::Result<u64, HalError> {
        mm_heap::alloc_frames(mm_heap::order_for(bytes, 16384)).ok_or(HalError::OutOfMemory)
    }
}

struct SmcPort { kit: Rtkit<Regs, HeapBuffers, TimerClock>, ranges: Vec<DtbMemRegion>, shmem: Option<Regs> }
impl SmcLink for SmcPort {
    fn send(&mut self, msg: u64) -> core::result::Result<(), HalError> { self.kit.send(SMC_EP, msg).map_err(|_| HalError::Io) }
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
        let Some(s) = self.shmem else { return };
        for (k, chunk) in src.chunks(4).enumerate() {
            let at = (off + 4 * k) as u32;
            let mut word = s.read(at).unwrap_or(0).to_le_bytes();
            word[..chunk.len()].copy_from_slice(chunk);
            let _ = s.write(at, u32::from_le_bytes(word));
        }
    }
}

pub struct SmcTelemetry {
    smc: Smc<SmcPort, TimerClock>,
    keys: Vec<SmcKey>,
    pub fans: u8, pub temps: Vec<(SmcKey, i64)>, pub fan_rpm: Option<u32>,
}
impl SmcTelemetry {
    /// Wakes the SMC's RTKit, starts endpoint 0x20 and finds its temperature keys.
    pub fn probe(dtb: &DtbView, log: &mut dyn core::fmt::Write) -> core::result::Result<Self, String> {
        let node = dtb.find_by_compatible("apple,smc").filter(|n| n.is_enabled()).ok_or("no SMC node")?;
        let ranges: Vec<_> = (0..4).map_while(|i| node.reg(i)).map(|(base, size)| DtbMemRegion { base, size }).collect();
        let asc_base = ranges.first().ok_or("SMC has no registers")?.base;
        let asc = Regs::map(asc_base, ASC_MAILBOX + 0x4000)?;
        let mbox = asc.sub(ASC_MAILBOX, 0x4000);
        let control = asc.read(apple_rtkit::mailbox::ASC_CPU_CONTROL)?;
        let regs = MailboxKind::AscV4.regs();
        let _ = writeln!(
            log,
            "[smc] ASC {asc_base:#x}: CPU_CONTROL {control:#x}, mailbox A2I {:#x} I2A {:#x}",
            mbox.read(regs.a2i_control)?,
            mbox.read(regs.i2a_control)?
        );
        // Firmware may have left the coprocessor asleep: asking for ON makes it say HELLO again.
        let wake = MboxMsg::new(rtkit::EP_MGMT, rtkit::pwr_state(rtkit::MGMT_IOP_PWR_STATE, rtkit::PWR_ON));
        if !Mailbox::new(mbox, MailboxKind::AscV4).try_send(wake) {
            return Err("SMC mailbox full".into());
        }
        let mut kit = Rtkit::new(mbox, MailboxKind::AscV4, Some(asc.sub(0, 0x4000)), HeapBuffers, TimerClock);
        kit.boot().map_err(|e| format!("RTKit boot: {e:?}"))?;
        kit.start_endpoint(SMC_EP).map_err(|e| format!("start endpoint: {e:?}"))?;
        let _ = writeln!(log, "[smc] RTKit v{} up, endpoint {SMC_EP:#x} started", kit.version());
        let mut smc = Smc::new(SmcPort { kit, ranges, shmem: None }, TimerClock);
        let shmem = smc.init().map_err(|e| format!("SMC init: {e:?}"))?;
        let count = smc.key_count().map_err(|e| format!("#KEY: {e:?}"))?;
        // The key table is sorted: scan up to the end of the T keys, keep the first few. A
        // count read in the wrong byte order ends at the first index the SMC refuses.
        let mut keys = Vec::new();
        let (mut cpu, mut gpu) = (0, 0);
        for i in 0..count {
            let Ok(k) = smc.key_by_index(i) else { break };
            let [c0, c1, ..] = k.bytes();
            if c0 > b'T' {
                break;
            }
            if (c0, c1) == (b'T', b'p') && cpu < 4 || (c0, c1) == (b'T', b'g') && gpu < 2 {
                *(if c1 == b'p' { &mut cpu } else { &mut gpu }) += 1;
                keys.push(k);
            }
        }
        let fans = smc.fan_count().unwrap_or(0);
        let _ = writeln!(log, "[smc] shmem {shmem:#x}, {count} keys, {} temperature keys, {fans} fan(s)", keys.len());
        let mut t = Self { smc, keys, fans, temps: Vec::new(), fan_rpm: None };
        t.refresh().map_err(String::from)?;
        Ok(t)
    }

    /// Rereads the temperatures and the first fan.
    pub fn refresh(&mut self) -> Result<()> {
        self.temps.clear();
        for &k in &self.keys {
            match self.smc.read_milli(k) {
                Ok(v) => self.temps.push((k, v)),
                Err(apple_smc::SmcError::Timeout) => return Err("SMC stopped answering"),
                Err(_) => {}
            }
        }
        self.fan_rpm = if self.fans > 0 { self.smc.fan_rpm(0).ok() } else { None };
        Ok(())
    }

    pub fn restart(&mut self) -> Result<()> { self.smc.restart().map_err(|_| "SMC refused restart") }
}

// --- USB-C console -------------------------------------------------------------------------------
const EVENT_BYTES: usize = 4096;
const TRB_STRIDE: usize = 512;
const IN_SIZE: usize = 32 * 1024;
const DSTS_HALTED: u32 = 1 << 22;
const EP_COUNT: usize = 6;
// Slab offsets, which are also the device's IOVAs: event ring, TRBs, then one buffer per endpoint.
const BUF: [usize; EP_COUNT] = [BOUNCE_IOVA as usize, 12288, 16384, 32768, 0, 0];
const CAPACITY: [usize; EP_COUNT] = [4096, 4096, 16384, IN_SIZE, 0, 0];
/// 64 KiB: room for the DART's three 16 KiB tables, and for the slab.
const DMA_ORDER: usize = 4;

#[derive(Clone, Copy)]
struct Transfer { length: usize, resource: u8 }
#[derive(Clone, Copy, PartialEq)]
enum Tx { Idle, Log, Ack { reboot: bool } }

pub struct UsbConsole {
    // The controller, its DART stream, and the physical frames of the tables and the slab.
    regs: Regs, dart: Regs, sid: u8, tables: u64, slab: u64,
    active: [Option<Transfer>; EP_COUNT], enabled: u32, ep0: Ep0,
    // OTA framing on bulk OUT: refused payload bytes still to skip, unread bytes, what IN carries.
    parser: OtaStreamParser, discard: usize, seq: u32, rx: (usize, usize), tx: Tx,
    event: usize, epoch: u32, capability: u32, fault_check: u64,
    pub fault: Option<DartFault>,
    /// A `Reboot` frame was acknowledged.
    pub reboot: bool,
}
impl UsbConsole {
    /// Brings the port named by the FDT up in device mode. Stage-1 left it powered and halted.
    pub fn probe(dtb: &DtbView, chip: u16) -> Result<Self> {
        let n = dtb.find_by_compatible("makepad,apple-usb-drd").filter(|n| n.is_enabled()).ok_or("no USB-C port in the FDT")?;
        let len = usb::depcmd_regs(5)[3] + 4;
        let (dwc3, _) = n.reg_by_name("dwc3").filter(|r| r.1 >= u64::from(len)).ok_or("DWC3 registers missing or short")?;
        let (dart_base, _) = n.reg_by_name("dart").ok_or("no DART registers")?;
        let sid = n.prop("apple,dart-sid").and_then(|p| p.as_u32()).and_then(|s| u8::try_from(s).ok()).ok_or("no DART stream")?;
        let regs = Regs::map(dwc3, len)?;
        let id = regs.read(usb::GSNPSID)?;
        if !usb::known_core(id) {
            return Err("DWC3 unpowered or unknown");
        }
        let gctl = regs.read(usb::GCTL)?;
        if gctl & (1 << 11) != 0 {
            return Err("USB core held in reset");
        }
        let dart = Regs::map(dart_base, dart::ttbr(sid) + 4)?;
        let tables = mm_heap::alloc_frames(DMA_ORDER).ok_or("no memory for DART tables")?;
        let Some(slab) = mm_heap::alloc_frames(DMA_ORDER) else {
            mm_heap::free_frames(tables, DMA_ORDER);
            return Err("no memory for the USB slab");
        };
        let now = timer::counter();
        let mut dev = Self {
            regs, dart, sid, tables, slab, active: [None; EP_COUNT], enabled: 0,
            // pid.codes' shared development VID and test PID for a private prototype.
            ep0: Ep0::new(0x1209, 0x0001),
            parser: OtaStreamParser::new(u32::MAX as usize), discard: 0, seq: 0, rx: (0, 0), tx: Tx::Idle, event: 0,
            // Ping detail as Stage-1 gives it: chip, MMU on, EL1.
            epoch: now as u32, capability: u32::from(chip) << 16 | 1 << 2 | 1, fault_check: now, fault: None, reboot: false,
        };
        let started = (|| {
            regs.write(usb::GCTL, (gctl & !usb::GCTL_PRTCAPDIR) | usb::GCTL_DEVICE)?;
            regs.update(usb::DCTL, usb::DCTL_RUN_STOP, 0)?;
            regs.wait(usb::DSTS, DSTS_HALTED, DSTS_HALTED, "DWC3 halt timeout")?;
            regs.update(usb::DCTL, usb::DCTL_CSFTRST, usb::DCTL_CSFTRST)?;
            regs.wait(usb::DCTL, usb::DCTL_CSFTRST, 0, "USB device reset/PHY timeout")?;
            dev.enable_dart()?;
            dev.start_events()
        })();
        if let Err(e) = started {
            dev.quiesce();
            return Err(e);
        }
        Ok(dev)
    }

    fn ptr(&self, off: usize) -> *mut u8 { (phys_to_virt(self.slab) + off as u64) as *mut u8 }
    fn sync(&self, off: usize, len: usize) { dma_sync(phys_to_virt(self.slab) + off as u64, len) }

    /// One translating stream over the slab, with the T8110 two- or three-table walk.
    fn enable_dart(&self) -> Result<()> {
        let r = self.dart;
        let (pa_bits, va_bits) = dart::address_widths(r.read(dart::PARAMS3)?);
        if pa_bits != 42
            || !(32..=42).contains(&va_bits)
            || (r.read(0)? >> 24) & 15 != 14
            || u32::from(self.sid) >= r.read(0xc)? & 0x1ff
            || r.read(0x200)? & 1 != 0
        {
            return Err("unsupported or locked DART");
        }
        if self.tables & 0x3fff != 0 || self.slab & 0x3fff != 0 {
            return Err("DMA memory not 16 KiB aligned");
        }
        // SAFETY: fresh frames of our own, 64 KiB aligned, reachable through the direct map.
        let t = unsafe { &mut *(phys_to_virt(self.tables) as *mut DartTables) };
        let _ = t.map_dma_slab(self.tables, self.slab).map_err(|_| "invalid DART table addresses")?;
        unsafe { core::ptr::write_bytes(self.ptr(0), 0, DMA_SLAB_BYTES) };
        dma_sync(phys_to_virt(self.tables), core::mem::size_of::<DartTables>());
        self.sync(0, DMA_SLAB_BYTES);
        self.dart_off()?;
        let root = dart::ttbr_for_va_bits(self.tables, va_bits).map_err(|_| "invalid DART root table")?;
        let mode = if va_bits > 36 { dart::TCR_TRANSLATE | (1 << 3) } else { dart::TCR_TRANSLATE };
        let installed = (|| {
            r.write(dart::ttbr(self.sid), root)?;
            r.write(dart::tcr(self.sid), mode)?;
            if r.read(dart::ttbr(self.sid))? != root || r.read(dart::tcr(self.sid))? != mode {
                return Err("DART rejected root or translate mode");
            }
            self.dart_flush()?;
            let (bank, mask) = dart::stream_bit(self.sid);
            r.write(dart::ENABLE_STREAMS + bank, mask)
        })();
        if installed.is_err() {
            let _ = self.dart_off();
        }
        installed
    }
    fn dart_flush(&self) -> Result<()> {
        self.dart.wait(dart::TLB_CMD, dart::TLB_BUSY, 0, "DART TLB timeout")?;
        self.dart.write(dart::TLB_CMD, dart::flush_sid(self.sid))?;
        self.dart.wait(dart::TLB_CMD, dart::TLB_BUSY, 0, "DART TLB timeout").map(|_| ())
    }
    fn dart_off(&self) -> Result<()> {
        let (bank, mask) = dart::stream_bit(self.sid);
        self.dart.write(dart::DISABLE_STREAMS + bank, mask)?;
        self.dart.write(dart::tcr(self.sid), 0)?;
        self.dart.write(dart::ttbr(self.sid), 0)?;
        self.dart_flush()
    }

    fn start_events(&mut self) -> Result<()> {
        let r = self.regs;
        r.write(usb::GEVNTADRLO, EVENT_RING_IOVA)?;
        r.write(usb::GEVNTADRHI, 0)?;
        r.write(usb::GEVNTSIZ, EVENT_BYTES as u32 | (1 << 31))?;
        let count = r.read(usb::GEVNTCOUNT)? & 0xfffc;
        if count != 0 {
            r.write(usb::GEVNTCOUNT, count)?;
        }
        r.update(usb::DCFG, 7 | (0x7f << 3), usb::DCFG_HS)?;
        r.write(usb::DEVTEN, 7)?;
        let mut ep0 = core::mem::replace(&mut self.ep0, Ep0::new(0, 0));
        let mut ok = Ok(());
        ep0.start(|op| {
            if ok.is_ok() {
                ok = self.op(op);
            }
        });
        self.ep0 = ep0;
        ok?;
        r.update(usb::DCTL, usb::DCTL_RUN_STOP, usb::DCTL_RUN_STOP)?;
        r.wait(usb::DSTS, DSTS_HALTED, 0, "USB run/PHY timeout").map(|_| ())
    }

    /// Stops the controller and its DMA: transfers ended, run/stop cleared, stream disabled.
    pub fn quiesce(&mut self) {
        let _ = self.cancel(0);
        let _ = self.regs.update(usb::DCTL, usb::DCTL_RUN_STOP, 0);
        let _ = self.regs.wait(usb::DSTS, DSTS_HALTED, DSTS_HALTED, "DWC3 halt timeout");
        let _ = self.regs.write(usb::DEVTEN, 0);
        let _ = self.dart_off();
    }

    fn command(&self, c: DepCommand) -> Result<u32> {
        let [p2, p1, p0, cmd] = usb::depcmd_regs(c.ep);
        let busy = 1 << 10;
        self.regs.wait(cmd, busy, 0, "endpoint busy")?;
        self.regs.write(p2, c.par2)?;
        self.regs.write(p1, c.par1)?;
        self.regs.write(p0, c.par0)?;
        self.regs.write(cmd, c.cmd)?;
        let result = self.regs.wait(cmd, busy, 0, "endpoint command timeout")?;
        let status = (result >> 12) & 15;
        // A bus reset can retire a transfer before its cancellation.
        if status != 0 && !(c.cmd & 15 == 8 && status == 1) {
            return Err("endpoint command rejected");
        }
        Ok(result)
    }
    fn transfer(&mut self, ep: u8, kind: TrbKind, n: usize, bytes: Option<&[u8]>) -> Result<()> {
        let i = usize::from(ep);
        if i >= EP_COUNT || n > CAPACITY[i] || self.active[i].is_some() {
            return Err("invalid or busy endpoint transfer");
        }
        if let Some(data) = bytes {
            unsafe { core::ptr::copy_nonoverlapping(data.as_ptr(), self.ptr(BUF[i]), n.min(data.len())) };
        }
        // Clean OUT buffers too: no dirty line may later land over device data.
        self.sync(BUF[i], n);
        let trb = Trb::transfer(BUF[i] as u64, n as u32, kind).ok_or("invalid TRB length")?;
        let pos = TRB_RING_IOVA as usize + i * TRB_STRIDE;
        unsafe { core::ptr::copy_nonoverlapping(trb.encode().as_ptr(), self.ptr(pos), 16) };
        self.sync(pos, 16);
        let cmd = self.command(DepCommand::start_transfer(ep, pos as u64))?;
        self.active[i] = Some(Transfer { length: n, resource: ((cmd >> 16) & 0x7f) as u8 });
        Ok(())
    }
    fn cancel(&mut self, first: usize) -> Result<()> {
        for ep in first..EP_COUNT {
            if let Some(t) = self.active[ep] {
                self.command(DepCommand::end_transfer(ep as u8, t.resource).ok_or("invalid transfer resource")?)?;
                self.active[ep] = None;
            }
        }
        Ok(())
    }
    fn op(&mut self, op: GadgetOp) -> Result<()> {
        match op {
            GadgetOp::Command(c) => self.command(c).map(|_| ()),
            GadgetOp::Address(a) => self.regs.update(usb::DCFG, 0x7f << 3, u32::from(a) << 3),
            GadgetOp::EnableEndpoints(mask) => {
                self.enabled = mask;
                self.regs.write(usb::DALEPENA, mask)
            }
            GadgetOp::CancelTransfers => self.cancel(0),
            GadgetOp::CancelDataTransfers => self.cancel(2),
            GadgetOp::Transfer { ep, kind, data: ControlBuffer::In(data) } => self.transfer(ep, kind, data.len(), Some(data)),
            GadgetOp::Transfer { ep, kind, data: ControlBuffer::Out(n) } => {
                let n = if kind == TrbKind::ControlData { usize::from(n).next_multiple_of(64) } else { usize::from(n) };
                self.transfer(ep, kind, n, None)
            }
        }
    }
    /// The finished transfer of `ep`: bytes moved and TRB status, None for a stale completion.
    fn complete(&mut self, ep: usize) -> Result<Option<(usize, u8)>> {
        let Some(t) = self.active.get(ep).copied().flatten() else { return Ok(None) };
        let pos = TRB_RING_IOVA as usize + ep * TRB_STRIDE;
        self.sync(pos, 16);
        let trb = Trb::decode(unsafe { core::slice::from_raw_parts(self.ptr(pos), 16) }).ok_or("invalid completed TRB")?;
        if trb.control & 1 != 0 {
            return Ok(None);
        }
        let actual = t.length.checked_sub(trb.residual() as usize).ok_or("invalid TRB residual")?;
        self.active[ep] = None;
        if ep & 1 == 0 {
            self.sync(BUF[ep], actual);
        }
        Ok(Some((actual, trb.status())))
    }

    fn event(&mut self, event: Dwc3Event) -> Result<()> {
        let mut received = [0u8; 64];
        let (mut length, mut status) = (0, 0);
        if let Dwc3Event::Complete { ep, status: flags, .. } = event {
            let Some((n, s)) = self.complete(ep as usize)? else { return Ok(()) };
            if ep >= 2 && (s != 0 || flags & 1 != 0) {
                return Err("USB bulk transfer failed");
            }
            match ep {
                0 => {
                    length = n.min(received.len());
                    unsafe { core::ptr::copy_nonoverlapping(self.ptr(BUF[0]), received.as_mut_ptr(), length) };
                }
                1 => {}
                2 => {
                    self.rx = (0, n);
                    return Ok(());
                }
                3 => {
                    if self.tx == (Tx::Ack { reboot: true }) {
                        self.reboot = true;
                    }
                    self.tx = Tx::Idle;
                    return Ok(());
                }
                _ => return Ok(()),
            }
            status = s;
        }
        if event == Dwc3Event::ConnectDone {
            self.ep0.speed = Usb2Speed::from_dsts(self.regs.read(usb::DSTS)?).ok_or("unsupported USB speed")?;
        }
        let dtr = self.ep0.control_lines & 1;
        let mut ep0 = core::mem::replace(&mut self.ep0, Ep0::new(0, 0));
        let (mut ok, mut reset) = (Ok(()), false);
        ep0.event(event, status, &received[..length], |op| {
            reset |= matches!(op, GadgetOp::CancelDataTransfers | GadgetOp::CancelTransfers);
            if ok.is_ok() {
                ok = self.op(op);
            }
        });
        self.ep0 = ep0;
        ok?;
        if !reset && dtr != 0 && self.ep0.control_lines & 1 == 0 {
            // A terminal closed mid-frame without a bus reset: retire its DMA and framing.
            self.cancel(2)?;
            reset = true;
        }
        if reset {
            self.parser.reset();
            (self.discard, self.rx, self.tx) = (0, (0, 0), Tx::Idle);
        }
        Ok(())
    }

    /// Feeds bulk OUT bytes to the OTA parser. Frames with a payload are skipped whole.
    fn receive(&mut self, bytes: &[u8]) -> (usize, Option<(OtaAck, bool)>) {
        let mut used = 0;
        while used < bytes.len() {
            let step = if self.discard != 0 {
                let n = self.discard.min(bytes.len() - used);
                used += n;
                self.discard -= n;
                if self.discard != 0 {
                    continue;
                }
                ParseStep::Error(OtaStatus::UnsupportedKind)
            } else {
                used += 1;
                self.parser.push_header_byte(bytes[used - 1])
            };
            let (status, detail, reboot) = match step {
                ParseStep::NeedMore => continue,
                ParseStep::HeaderReady(h) => {
                    (self.seq, self.discard) = (h.seq, h.payload_len as usize);
                    self.parser.reset();
                    continue;
                }
                ParseStep::Error(e) => (e, 0, false),
                ParseStep::FrameComplete(h) => {
                    self.seq = h.seq;
                    match h.push_kind() {
                        _ if h.flags & !OTA_FLAG_EXPECT_ACK != 0 => (OtaStatus::BadPayload, 0, false),
                        Some(PushKind::Ping) => (OtaStatus::Ok, self.capability, false),
                        Some(PushKind::Reboot) => (OtaStatus::Ok, 0, true),
                        _ => (OtaStatus::UnsupportedKind, 0, false),
                    }
                }
            };
            return (used, Some((OtaAck::new(status, self.seq, self.epoch, detail), reboot)));
        }
        (used, None)
    }

    fn mps(&self) -> usize { if self.high_speed() { 512 } else { 64 } }
    pub fn configured(&self) -> bool { self.ep0.configuration == 1 }
    pub fn terminal_open(&self) -> bool { self.configured() && self.ep0.control_lines & 1 != 0 }
    pub fn high_speed(&self) -> bool { self.ep0.speed == Usb2Speed::High }

    fn pump(&mut self) -> Result<()> {
        if !self.configured() || self.enabled & 0x0c != 0x0c || self.tx != Tx::Idle {
            return Ok(());
        }
        if self.rx.0 < self.rx.1 {
            // SAFETY: the bulk OUT buffer is ours until the next OUT transfer is armed below.
            let bytes = unsafe { core::slice::from_raw_parts(self.ptr(BUF[2] + self.rx.0), self.rx.1 - self.rx.0) };
            let (used, ack) = self.receive(bytes);
            self.rx.0 += used;
            if let Some((ack, reboot)) = ack {
                let ack = ack.to_bytes();
                self.tx = Tx::Ack { reboot };
                return self.transfer(3, TrbKind::Normal, ack.len(), Some(&ack));
            }
        }
        if self.active[2].is_none() {
            // One packet always completes, an exact-MPS serial write without a ZLP included.
            self.transfer(2, TrbKind::Normal, self.mps(), None)?;
        }
        if self.ep0.control_lines & 1 != 0 {
            let mut chunk = [0u8; 2047];
            let n = log_take(&mut chunk, self.mps());
            if n != 0 {
                self.tx = Tx::Log;
                return self.transfer(3, TrbKind::Normal, n, Some(&chunk[..n]));
            }
        }
        Ok(())
    }

    /// Handles every pending controller event, then moves console and OTA bytes.
    pub fn poll(&mut self) -> Result<()> {
        let now = timer::counter();
        if now.wrapping_sub(self.fault_check) >= timer::freq_hz() {
            self.fault_check = now;
            let status = self.dart.read(0x100)?;
            if status & (1 << 31) != 0 && (status >> 20) & 255 == u32::from(self.sid) {
                let iova = u64::from(self.dart.read(0x170)?) | u64::from(self.dart.read(0x174)?) << 32;
                self.fault = decode_fault(apple_dart::DartGen::T8110, status, iova);
                return Err("USB DART translation fault");
            }
        }
        for _ in 0..EVENT_BYTES / 4 {
            let count = self.regs.read(usb::GEVNTCOUNT)? & 0xffff;
            if count as usize > EVENT_BYTES || count % 4 != 0 {
                return Err("USB event ring overflow");
            }
            if count == 0 {
                break;
            }
            let pos = self.event;
            self.sync(pos, 4);
            let word = unsafe { core::ptr::read_volatile(self.ptr(pos).cast::<u32>()) };
            self.event = (pos + 4) % EVENT_BYTES;
            self.regs.write(usb::GEVNTCOUNT, 4)?;
            self.event(Dwc3Event::decode(u32::from_le(word)))?;
        }
        self.pump()
    }
}

/// Restarts through the first watchdog: compare 1, reset enabled.
pub fn watchdog_restart(dtb: &DtbView) -> Result<()> {
    let n = dtb.find_by_compatible("apple,wdt").ok_or("no watchdog")?;
    let (base, _) = n.reg(0).ok_or("watchdog has no registers")?;
    let r = Regs::map(base, 0x20)?;
    r.write(0x10, 0).and_then(|_| r.write(0x14, 1)).and_then(|_| r.write(0x1c, 4))
}

/// Register accesses the driver crates made that aborted or left their window.
pub fn seam_faults() -> u32 { SEAM_FAULTS.load(Ordering::Relaxed) }
