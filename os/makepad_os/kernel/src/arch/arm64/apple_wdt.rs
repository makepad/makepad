//! Early Apple reset path, independent of the heap, UART and USB controller.
use super::super::timer;
use super::apple_hw::{self, Regs, Result};
use super::apple_m0_contract::{wdt_recovery_writes, wdt_reset_writes, WDT_RECOVERY_CHANNEL, WDT_RECOVERY_SECS};
use core::arch::asm;
use core::fmt::{self, Write};
use core::panic::PanicInfo;
use core::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use makepad_os_core::dtb::DtbView;

static APPLE_ACTIVE: AtomicBool = AtomicBool::new(false);
static FAULT_ENTERED: AtomicBool = AtomicBool::new(false);
static WDT_VA: AtomicU64 = AtomicU64::new(0);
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
    // Keep a bounded WD1 recovery watchdog armed through early Stage-2 bring-up until the USB
    // console (or Ethernet) is confirmed up; disarm_recovery() turns it off on entry to the loop.
    let _ = arm_recovery(WDT_RECOVERY_SECS);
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
    regs.read(WDT_RECOVERY_CHANNEL + 12).is_ok_and(|v| v & 4 != 0)
}

/// Disarms all legacy WDT channels once Stage-2 bring-up has a live console/network path.
pub fn disarm_recovery() -> bool {
    let va = WDT_VA.load(Ordering::Acquire);
    if va == 0 {
        return false;
    }
    let regs = Regs::from_va(va, WDT_LEN);
    let mut ok = true;
    for off in [0x0c, 0x1c, 0x2c] {
        ok &= disarm(regs, off, 5, 0) == Ok(true);
    }
    unsafe { asm!("dsb sy", options(nostack)) };
    ok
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
    let regs = if va == 0 { Regs::map(0x3_882b_0000, WDT_LEN).ok() } else { Some(Regs::from_va(va, WDT_LEN)) };
    if let Some(regs) = regs {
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

struct FaultLine { bytes: [u8; 256], used: usize }
impl Write for FaultLine {
    fn write_str(&mut self, s: &str) -> fmt::Result {
        for b in s.bytes().take(self.bytes.len() - 1 - self.used) {
            self.bytes[self.used] = if matches!(b, b'\r' | b'\n') { b' ' } else { b };
            self.used += 1;
        }
        Ok(())
    }
}
fn report(args: fmt::Arguments<'_>) -> ! {
    let mut line = FaultLine { bytes: [0; 256], used: 0 };
    let _ = line.write_fmt(args);
    line.bytes[line.used] = b'\n';
    apple_hw::log(&line.bytes[..=line.used]);
    reboot_now(1)
}

pub fn fatal_panic(info: &PanicInfo) -> ! {
    mask_exceptions();
    if FAULT_ENTERED.swap(true, Ordering::AcqRel) { halt(); }
    // A user-defined Display implementation in a dynamic panic message may allocate or panic.
    let msg = info.message().as_str().unwrap_or("kernel panic");
    if let Some(loc) = info.location() {
        report(format_args!("[PANIC] {}:{} {msg}", loc.file(), loc.line()))
    }
    report(format_args!("[PANIC] {msg}"))
}

pub extern "C" fn fatal_fault(esr: u64, elr: u64, far: u64, spsr: u64, kind: u64) -> ! {
    mask_exceptions();
    if FAULT_ENTERED.swap(true, Ordering::AcqRel) { halt(); }
    report(format_args!("[FAULT] kind={kind} esr={esr:#x} elr={elr:#x} far={far:#x} spsr={spsr:#x}"))
}
