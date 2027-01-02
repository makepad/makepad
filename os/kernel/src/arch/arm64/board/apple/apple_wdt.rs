//! Early Apple reset path, independent of the heap, UART and USB controller, and the one
//! terminal path every Apple fatal takes: crash slot on the internal SSD first, then USB-C,
//! then the reset.
use super::super::timer;
use super::apple_hw::{self, Regs, Result};
use super::apple_m0_contract::{
    recovery_seconds, wdt_recovery_writes, wdt_reset_writes, GpuDeadline, WDT_RECOVERY_CHANNEL, WDT_RECOVERY_MAX_SECS, WDT_RECOVERY_SECS,
};
use core::arch::asm;
use core::fmt::{self, Write};
use core::panic::PanicInfo;
use core::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use makepad_os_core::crash_slot::{CrashArch, CrashDetail, CrashReason};
use makepad_os_core::dtb::DtbView;

static APPLE_ACTIVE: AtomicBool = AtomicBool::new(false);
/// The CPU running the terminal path; `usize::MAX` until a fatal claims it.
static FATAL_OWNER: AtomicUsize = AtomicUsize::new(usize::MAX);
/// When the armed WD1 resets the machine (monotonic ns); 0 while none is armed.
static WD1_DEADLINE: AtomicU64 = AtomicU64::new(0);
pub(in crate::arch::arm64) static WDT_VA: AtomicU64 = AtomicU64::new(0);
static AP_WDT_OK: AtomicBool = AtomicBool::new(false);
const WDT_LEN: u32 = 0x30;

pub fn mark_apple_active() { APPLE_ACTIVE.store(true, Ordering::Release); }
pub fn is_apple_active() -> bool { APPLE_ACTIVE.load(Ordering::Acquire) }
pub fn ap_wdt_ok() -> bool { AP_WDT_OK.load(Ordering::Acquire) }

fn disarm(regs: Regs, off: u32, mask: u32, preserve: u32) -> Result<bool> {
    let v = regs.read(off)?;
    if v & mask == 0 { return Ok(true); }
    regs.write(off, v & preserve)?;
    Ok(regs.read(off)? & mask == 0)
}

pub fn init_from_dtb(dtb: &DtbView) -> Result<()> {
    AP_WDT_OK.store(false, Ordering::Release);
    let node = dtb.find_node(|n| n.is_enabled() && n.is_compatible("apple,wdt")).ok_or("no Apple watchdog")?;
    let (base, _) = node.reg(0).filter(|r| r.1 >= u64::from(WDT_LEN)).ok_or("short watchdog window")?;
    let regs = Regs::map(base, WDT_LEN)?;
    WDT_VA.store(regs.va(), Ordering::Release);

    let mut verified = true;
    for off in [0x0c, 0x1c, 0x2c] {
        verified &= disarm(regs, off, 5, 0) == Ok(true);
    }
    let named = |name| {
        let (base, _) = node.reg_by_name(name).filter(|r| r.1 >= 4)?;
        Regs::map(base, 4).ok()
    };
    if let (Some(deadline), Some(config)) = (named("ap-deadline"), named("ap-config")) {
        verified &= disarm(deadline, 0, u32::MAX, 0) == Ok(true);
        verified &= disarm(config, 0, 0xff, 0xffff_ff00) == Ok(true);
        AP_WDT_OK.store(verified, Ordering::Release);
    }
    if !arm_recovery(WDT_RECOVERY_SECS) { return Err("WD1 failed to arm"); }
    Ok(())
}

/// Arms (or kicks) WD1 with a `secs`-second hardware reset timeout (`1..=170 s` at 24 MHz).
pub fn arm_recovery(secs: u32) -> bool {
    let va = WDT_VA.load(Ordering::Acquire);
    if va == 0 {
        return false;
    }
    let regs = Regs::from_va(va, WDT_LEN);
    for (off, value) in wdt_recovery_writes(secs) {
        if regs.write(off, value).is_err() {
            return false;
        }
    }
    unsafe { asm!("dsb sy", options(nostack)) };
    let armed = regs.read(WDT_RECOVERY_CHANNEL + 12).is_ok_and(|v| v & 4 != 0);
    if armed {
        let ns = u64::from(secs.clamp(1, WDT_RECOVERY_MAX_SECS)) * 1_000_000_000;
        WD1_DEADLINE.store(timer::monotonic_ns().saturating_add(ns), Ordering::Release);
    }
    armed
}

/// The last pass of `apple-svc`. `apple-house` feeds WD1, so it must vouch for that thread too.
static SERVICE_PROGRESS: AtomicU64 = AtomicU64::new(0);
static UI_PROGRESS: AtomicU64 = AtomicU64::new(0);
static STORE_PROGRESS: AtomicU64 = AtomicU64::new(0);
static GPU: GpuDeadline = GpuDeadline::new();

/// The answer to the bridge's acquire of `slot`: only a buffer it got starts the deadline.
pub(super) fn frame_acquired(slot: Option<usize>) -> i32 { GPU.acquired(slot, timer::monotonic_ns()) }

pub(super) fn end_frame() { GPU.returned(); }

/// The GPU cannot start again: WD1 resets the machine, through the crash slot.
pub(super) fn gpu_lost() { GPU.lose(timer::monotonic_ns()); }

pub(in crate::arch::arm64) fn ui_progress() {
    UI_PROGRESS.store(timer::monotonic_ns(), Ordering::Release);
}

pub(super) fn service_progress() {
    SERVICE_PROGRESS.store(timer::monotonic_ns(), Ordering::Release);
}

pub(super) fn store_progress() {
    STORE_PROGRESS.store(timer::monotonic_ns(), Ordering::Release);
}

/// The last part of WD1's timeout, in which a stall ends through the crash slot rather than
/// in WD1's bare reset.
const PRE_BITE_NS: u64 = WDT_RECOVERY_SECS as u64 * 1_000_000_000 / 4;

/// What stopped vouching for the machine: the oldest progress stamp.
#[derive(Clone, Copy)]
pub(super) enum Stall {
    Ui,
    Storage,
    Gpu,
    Service,
}

impl fmt::Display for Stall {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self { Self::Ui => "UI", Self::Storage => "storage", Self::Gpu => "GPU", Self::Service => "device service" })
    }
}

/// A running thread alone cannot vouch for a blocked compositor, store or device service. An
/// idle, unlocked store that nobody reads is healthy. Busy ANS requests report each successful chunk.
/// A stall is not rearmed: in the last quarter before WD1 would reset the machine, it ends
/// in `fatal_watchdog`, so a hang reaches the crash slot.
pub(super) fn kick_jit() {
    if super::super::boot_store::store_idle() { store_progress(); }
    let now = timer::monotonic_ns();
    let ui = UI_PROGRESS.load(Ordering::Acquire);
    let store = STORE_PROGRESS.load(Ordering::Acquire);
    let gpu = GPU.since();
    let service = SERVICE_PROGRESS.load(Ordering::Acquire);
    match recovery_seconds(now, ui.min(service), store, gpu) {
        Some(secs) if u64::from(secs) * 1_000_000_000 > PRE_BITE_NS => {
            let _ = arm_recovery(secs);
        }
        _ => {
            let (stall, since) = [(Stall::Ui, ui), (Stall::Storage, store), (Stall::Gpu, gpu), (Stall::Service, service)]
                .into_iter().min_by_key(|&(_, at)| at).unwrap_or((Stall::Ui, ui));
            let deadline = WD1_DEADLINE.load(Ordering::Acquire);
            if deadline != 0 && now.saturating_add(PRE_BITE_NS) >= deadline {
                fatal_watchdog(stall, now.saturating_sub(since));
            }
            let _ = writeln!(apple_hw::LogWriter, "[wdt] {stall} progress stalled; crash capture before the WD1 reset; {}", apple_hw::smc_thermal());
        }
    }
}

#[inline(always)]
fn mask_exceptions() {
    unsafe { asm!("msr daifset, #0xf", "isb", options(nostack)) }
}

fn halt() -> ! {
    loop { unsafe { asm!("wfe", options(nomem, nostack)) } }
}

pub fn reboot_now(bite_ticks: u32) -> ! {
    mask_exceptions();
    apple_hw::install_guard();
    let va = WDT_VA.load(Ordering::Acquire);
    if va != 0 {
        let regs = Regs::from_va(va, WDT_LEN);
        for writes in wdt_reset_writes(bite_ticks) {
            for (off, value) in writes {
                if regs.write(off, value).is_err() { break; }
            }
            unsafe { asm!("dsb sy", options(nostack)) };
            timer::delay_us(50_000);
        }
    }
    halt()
}

struct FaultLine { bytes: [u8; 2048], used: usize }
impl Write for FaultLine {
    fn write_str(&mut self, s: &str) -> fmt::Result {
        for b in s.bytes().take(self.bytes.len() - 1 - self.used) {
            self.bytes[self.used] = if matches!(b, b'\r' | b'\n') { b' ' } else { b };
            self.used += 1;
        }
        Ok(())
    }
}

/// One bounded line into the log, with the thermal state. Returns where it starts, for the
/// USB flush.
fn log_line(args: fmt::Arguments<'_>) -> Option<usize> {
    let mut line = FaultLine { bytes: [0; 2048], used: 0 };
    let _ = line.write_fmt(args);
    let _ = write!(line, "; {}", apple_hw::smc_thermal());
    line.bytes[line.used] = b'\n';
    Some(apple_hw::log_fatal(&line.bytes[..=line.used]))
}

/// WD1's bound on the crash slot write, then on the USB flush.
const CAPTURE_SECS: u32 = 4;
const FLUSH_SECS: u32 = 2;

fn detail(reason: CrashReason) -> CrashDetail {
    CrashDetail::new(CrashArch::Aarch64, reason, super::super::core_index() as u32, timer::monotonic_ns())
}

/// Every fatal on the Apple board ends here: exceptions masked, the other CPUs stopped, WD1
/// armed as a safety net, `report` into the log, the crash slot written and flushed to the
/// internal SSD with the log's tail, the log flushed over USB-C, then the reset. `report`
/// returns where the USB flush starts (`None`: the session's own cursor). A fault inside this
/// path resets at once; a fatal on another CPU parks there.
fn terminal(detail: CrashDetail, report: impl FnOnce() -> Option<usize>) -> ! {
    mask_exceptions();
    let core = super::super::core_index();
    if let Err(owner) = FATAL_OWNER.compare_exchange(usize::MAX, core, Ordering::AcqRel, Ordering::Acquire) {
        if owner == core { reboot_now(1); }
        loop {
            super::apple_smp::stop_if_requested(core);
            // SAFETY: waiting for the owner's stop request; exceptions stay masked.
            unsafe { asm!("wfe", options(nomem, nostack)) };
        }
    }
    super::apple_smp::stop_others();
    // Bounds even a failing user Display implementation, a hung controller or a stalled USB port.
    let _ = arm_recovery(CAPTURE_SECS);
    let cursor = report();
    let capture = crate::crash_harvest::capture(&detail, None,
        |slot| apple_hw::log_tail(slot.console_room(), |text| slot.push_console(&[], text)),
        super::apple_nvme_hw::fatal_write_crash_slot);
    crate::crash_harvest::describe(capture, &mut apple_hw::LogWriter);
    let _ = arm_recovery(FLUSH_SECS);
    super::apple_jit::flush_fatal_log(cursor);
    reboot_now(1)
}

/// How far above the panicking frame a frame-pointer walk may read.
const PANIC_WALK_WINDOW: u64 = 1 << 20;

pub fn fatal_panic(info: &PanicInfo) -> ! {
    mask_exceptions();
    let mut d = detail(CrashReason::Panic);
    let (fp, sp): (u64, u64);
    // SAFETY: copies this frame's frame and stack pointers.
    unsafe { asm!("mov {}, x29", "mov {}, sp", out(reg) fp, out(reg) sp, options(nomem, nostack, preserves_flags)) };
    (d.sp, d.fp) = (Some(sp), Some(fp));
    d.walk_frame_pointers(fp, sp..sp.saturating_add(PANIC_WALK_WINDOW), super::super::vectors::read_kernel_word);
    terminal(d, || log_line(format_args!("[PANIC] {info}")))
}

#[cfg_attr(relax, makepad::allow_effect(indirect_open, unbounded_loop, reason = "fatal path: reports and resets the machine"))]
pub(in crate::arch::arm64) fn fatal_fiq_storm(cpu: usize, elr: u64) -> ! {
    let mut d = detail(CrashReason::FiqStorm);
    d.pc = Some(elr);
    terminal(d, || log_line(format_args!("[FIQ] 64 consecutive unrecognized interrupts on cpu={cpu} elr={elr:#x}; resetting")))
}

/// A stall `kick_jit` caught before WD1 would reset the machine without a word.
pub(super) fn fatal_watchdog(stall: Stall, stalled_ns: u64) -> ! {
    terminal(detail(CrashReason::Watchdog), || log_line(format_args!(
        "[WATCHDOG] {stall} progress stalled for {} ms; writing the crash slot before the WD1 reset", stalled_ns / 1_000_000
    )))
}

/// A fault the exception vectors could not handle (`uart8250::fatal`). They staged its
/// registers for the crash slot (`crash_harvest::stage_detail`); `report` prints it.
pub(in crate::arch::arm64) fn fatal_exception(report: impl FnOnce()) -> ! {
    terminal(detail(CrashReason::Other(0)), || {
        report();
        None
    })
}

pub extern "C" fn fatal_fault(
    esr: u64,
    elr: u64,
    far: u64,
    spsr: u64,
    kind: u64,
    cpu: u64,
    lr: u64,
    sp: u64,
) -> ! {
    mask_exceptions();
    let (mpidr, vbar): (u64, u64);
    // SAFETY: reading two system registers.
    unsafe {
        asm!("mrs {}, mpidr_el1", "mrs {}, vbar_el1", out(reg) mpidr, out(reg) vbar, options(nomem, nostack));
    }
    let reason = if kind % 4 == 0 { CrashReason::SyncFault } else { CrashReason::IrqFault };
    let mut d = CrashDetail::new(CrashArch::Aarch64, reason, cpu as u32, timer::monotonic_ns());
    (d.pc, d.sp, d.lr) = (Some(elr), Some(sp), Some(lr));
    (d.fault_addr, d.syndrome, d.flags, d.vector) = (Some(far), Some(esr), Some(spsr), Some(kind));
    terminal(d, || log_line(format_args!(
        "[FAULT] cpu={cpu} mpidr={mpidr:#x} kind={kind} esr={esr:#x} elr={elr:#x} far={far:#x} spsr={spsr:#x} lr={lr:#x} sp={sp:#x} vbar={vbar:#x}"
    )))
}
