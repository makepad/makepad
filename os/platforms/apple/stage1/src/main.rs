//! MakepadOS Apple Silicon stage-1, Boot #1: the HDMI + USB telemetry probe.
//!
//! Order matters on M4/M5, where the entry regime is not known yet (Outcome A: EL2, MMU off;
//! Outcome B: MMU on under SPTM/GL2). Nothing is dereferenced before `AT` has shown it reaches
//! the physical address we mean, and every peripheral access is guarded (dart_hw.rs):
//! 0. `_start` points VBAR at the guarded-MMIO vectors before any Rust runs;
//! 1. `CurrentEL` and the regime's `SCTLR.M`; `*_EL2` registers only at EL2;
//! 2. `boot_args` (at `x0`), read through guarded loads and parsed by core;
//! 3. the framebuffer (`v_base_addr` is physical), then the dark MakepadOS boot banner and log;
//! 4. the ADT (`device_tree_p` is virtual): identity and the `/arm-io/wdt*` nodes, each
//!    watchdog cleared, read back and shown;
//! 5. USB `MAKEPAD1` (ADT plan, or the T8132 plan on a blind boot);
//! 6. a 1 Hz heartbeat from `CNTPCT_EL0 / CNTFRQ_EL0` on HDMI and USB.
//!
//! Watchdog deadlines from entry identify the failed USB stage even with a dark framebuffer.
// The host-test target exercises the library. Entry, exception vectors and MMIO are bare-metal only.
#![cfg_attr(target_os = "none", no_std)]
#![no_main]
#![cfg(target_os = "none")]

#[macro_use]
#[path = "log.rs"]
mod boot_log;
mod log {
    pub use crate::boot_log::*;
    pub fn line(args: core::fmt::Arguments<'_>, screen: bool) {
        let before = len();
        crate::boot_log::line(args, screen);
        if len() == BOOT_LOG_BYTES { crate::trace::append_log_line(before, args); }
    }
}
mod adt;
mod arch;
mod chainload;
mod dart_hw;
mod dwc3_hw;
mod ota_rx;
mod entry;
mod fb;
pub mod pmu_boot;
mod spmi_hpm;
mod trace;
mod usb_phy;
mod wdt;

use crate::adt::{cell, enabled};
use crate::dwc3_hw::{FaultKind, PollError};
use crate::trace::*;
use crate::usb_phy::{StartError, UsbPlan};
use core::cell::UnsafeCell;
use core::fmt::Write;
use makepad_os_apple_core::apple_boot_args::{AppleBootArgs, BootArgsError, BOOT_ARGS_MIN_LEN};
use makepad_os_apple_core::apple_macho::{
    extract_embedded_kernel, EmbeddedKernelHeader, EMBEDDED_KERNEL_HEADER_LEN, STAGE1_PAGE_SIZE,
};
use makepad_os_core::dtb::DtbMemRegion as Region;
use makepad_os_apple_core::apple_adt::{AdtHardwareSummary, AdtView};

struct Racy<T>(UnsafeCell<T>);
// SAFETY: stage-1 runs on the boot CPU alone with interrupts masked.
unsafe impl<T> Sync for Racy<T> {}

static BOOT_ARGS: Racy<[u32; BOOT_ARGS_MIN_LEN / 4]> = Racy(UnsafeCell::new([0; BOOT_ARGS_MIN_LEN / 4]));
/// The watchdog a fail-loud reboot uses.
static REBOOT_WDT: Racy<Option<dart_hw::Registers>> = Racy(UnsafeCell::new(None));
#[cfg(not(feature = "pmu-ro-only"))]
static PMU_BOOT: Racy<Option<pmu_boot::PmuBoot>> = Racy(UnsafeCell::new(None));
/// Set on the first fatal report: a fault inside it ends in the reboot path, not recursion.
static FATAL: Racy<bool> = Racy(UnsafeCell::new(false));
/// Entry counter for the exception and panic paths.
static ENTRY_COUNTER: Racy<Option<u64>> = Racy(UnsafeCell::new(None));
const CAPTURE_SOCD_ON_UNCFG: bool = true;
const FATAL_REBOOT_SECS: u64 = 6;
/// USB-C `MAKEPAD1` override window before auto-launching an embedded Stage-2 kernel.
const AUTO_BOOT_WAIT_SECS: u64 = 3;
/// Hardware watchdog timeout armed across standalone Stage-2 handoff so a bad Stage-2 reboots cleanly.
const AUTO_BOOT_WDT_SECS: u64 = 30;
const PRIMARY_PORT_WINDOW_SECS: u64 = 48;
const FALLBACK_PORT_WINDOW_SECS: u64 = 18;
const UNCFG_REBOOT_SECS: u64 = PRIMARY_PORT_WINDOW_SECS + 2 * FALLBACK_PORT_WINDOW_SECS;
const POLL_FAULT_SECS: u64 = 98;
const LATE_OVERRUN_SECS: u64 = 106;
const RED: (u8, u8, u8) = (0xE0, 0x38, 0x38);
const GREEN: (u8, u8, u8) = (0x38, 0xD8, 0x88);
const WHITE: (u8, u8, u8) = (0xE8, 0xF2, 0xF6);
const YELLOW: (u8, u8, u8) = (0xFF, 0xC4, 0x36);

fn elapsed_ms(start: u64) -> u32 {
    let ms = arch::cntpct().wrapping_sub(start).saturating_mul(1000) / timer_freq();
    ms.min(u64::from(u32::MAX)) as u32
}

fn banner((r, g, b): (u8, u8, u8)) {
    log::with_console(|c| c.stage_banner(r, g, b));
}

/// Apple's generic timer runs at 24 MHz when `CNTFRQ_EL0` was left unset.
const DEFAULT_CNTFRQ: u64 = 24_000_000;

/// How a physical range was reached.
#[derive(Clone, Copy)]
pub(crate) enum Reach {
    /// MMU off: physical addresses are used as they are.
    Flat(u64),
    /// MMU on, through iBoot's linear map (`pa - phys_base + virt_base`).
    Linear(u64),
    /// MMU on, through an identity mapping.
    Identity(u64),
    Unreachable,
}

impl Reach {
    fn addr(self) -> Option<usize> {
        match self {
            Reach::Flat(v) | Reach::Linear(v) | Reach::Identity(v) => Some(v as usize),
            Reach::Unreachable => None,
        }
    }

    fn name(self) -> &'static str {
        match self {
            Reach::Flat(_) => "ok (MMU off, flat)",
            Reach::Linear(_) => "ok (linear map)",
            Reach::Identity(_) => "ok (identity map)",
            Reach::Unreachable => "UNMAPPED - not touched",
        }
    }
}

/// Finds an address that `AT` translates to `[pa, pa + len)` with the requested access.
pub(crate) fn reach(pa: u64, len: u64, write: bool, args: Option<&AppleBootArgs>, mmu_on: bool) -> Reach {
    let Some(last) = pa.checked_add(len.max(1) - 1) else { return Reach::Unreachable };
    let maps = |va: u64| {
        let Some(va_last) = va.checked_add(last - pa) else { return false };
        if arch::translate(va, write) != Some(pa) || arch::translate(va_last, write) != Some(last) {
            return false;
        }
        // Check interior pages too: iBoot need not map an entire register or RAM window linearly.
        if mmu_on {
            let mut off = 4096 - (va & 4095);
            while off < len {
                if arch::translate(va + off, write) != Some(pa + off) {
                    return false;
                }
                off += 4096;
            }
        }
        true
    };
    if !mmu_on {
        // Stage-1 translation is off: every address is physical, and `AT` is not asked (its
        // answer with SCTLR.M = 0 depends on TCR state iBoot left behind).
        return if last < (1u64 << 48) { Reach::Flat(pa) } else { Reach::Unreachable };
    }
    if let Some(va) = args.and_then(|a| a.pa_to_va(pa)) {
        if maps(va) {
            return Reach::Linear(va);
        }
    }
    if maps(pa) {
        Reach::Identity(pa)
    } else {
        Reach::Unreachable
    }
}

/// Printable ASCII of an ADT string list, NULs shown as `|`.
struct AdtStr<'a>(&'a [u8]);

impl core::fmt::Display for AdtStr<'_> {
    fn fmt(&self, f: &mut core::fmt::Formatter) -> core::fmt::Result {
        let trimmed = &self.0[..self.0.iter().rposition(|&c| c != 0).map_or(0, |i| i + 1)];
        for &c in trimmed.iter().take(96) {
            f.write_char(match c {
                0 => '|',
                0x20..=0x7E => c as char,
                _ => '?',
            })?;
        }
        Ok(())
    }
}

/// Reads `boot_args` at `x0` through guarded 32-bit loads; logs why when it cannot.
fn read_boot_args(x0: u64) -> Option<AppleBootArgs<'static>> {
    let len = BOOT_ARGS_MIN_LEN as u32;
    // No `{:?}`: the prebuilt core's Debug vtables carry absolute relocations a PIE cannot take.
    if arch::mmu_on() {
        let at = |va| arch::translate(va, false).unwrap_or(u64::MAX);
        let end = x0.checked_add(u64::from(len) - 1).map_or(u64::MAX, at);
        say!("boot_args x0={x0:#x}: AT {:#x} .. {end:#x} (all ones: fault)", at(x0));
    } else {
        say!("boot_args x0={x0:#x}: flat (MMU off)");
    }
    let regs = match dart_hw::Registers::map_va_ro(x0, len) {
        Ok(r) => r,
        Err(e) => {
            say!("boot_args unreadable: {e}");
            return None;
        }
    };
    // SAFETY: single-threaded; nothing else borrows BOOT_ARGS.
    let words = unsafe { &mut *BOOT_ARGS.0.get() };
    for (i, w) in words.iter_mut().enumerate() {
        match regs.read(i as u32 * 4) {
            Ok(v) => *w = v,
            Err(e) => {
                say!("boot_args word {i}: {e}");
                return None;
            }
        }
    }
    // SAFETY: the static outlives everything; u32 words are plain bytes, little-endian.
    let raw = unsafe { core::slice::from_raw_parts(words.as_ptr().cast::<u8>(), BOOT_ARGS_MIN_LEN) };
    match AppleBootArgs::parse(raw) {
        Ok(a) => Some(a),
        Err(e) => {
            let BootArgsError::Truncated = e;
            say!("boot_args truncated  first words {:#x} {:#x} {:#x} {:#x}", words[0], words[1], words[2], words[3]);
            None
        }
    }
}

fn dump_registers(el: u64, mmu_on: bool) {
    say!("CurrentEL={el}  SCTLR.M={}  DAIF={:#x}", mmu_on as u8, arch::daif());
    say!("SCTLR_EL1={:#018x}  TCR_EL1={:#018x}", arch::sctlr_el1(), arch::tcr_el1());
    say!("TTBR0_EL1={:#018x}  TTBR1_EL1={:#018x}", arch::ttbr0_el1(), arch::ttbr1_el1());
    say!("VBAR_EL1={:#018x}  MPIDR_EL1={:#018x}", arch::vbar_el1(), arch::mpidr_el1());
    let pfr1 = arch::id_aa64pfr1_el1();
    say!(
        "MIDR_EL1={:#010x}  ID_AA64PFR1_EL1={pfr1:#018x} (MTE={} SME={})  CNTFRQ_EL0={}",
        arch::midr_el1(),
        (pfr1 >> 8) & 0xF,
        (pfr1 >> 24) & 0xF,
        arch::cntfrq_el0()
    );
    if el == 2 {
        say!("SCTLR_EL2={:#018x}  HCR_EL2={:#018x}", arch::sctlr_el2(), arch::hcr_el2());
        say!("VBAR_EL2={:#018x}", arch::vbar_el2());
    }
}

fn dump_boot_args(x0: u64, args: &AppleBootArgs) {
    say!("boot_args @ {x0:#x}  rev {} ver {}  machine_type {}", args.revision, args.version, args.machine_type);
    say!("phys_base={:#x}  virt_base={:#x}", args.phys_base, args.virt_base);
    say!(
        "mem_size={:#x}  mem_size_actual={:#x}  top_of_kernel_data={:#x}",
        args.mem_size, args.mem_size_actual, args.top_of_kernel_data
    );
    let v = args.video;
    say!(
        "fb base={:#x} {}x{} stride={} depth_raw={:#x} display={}",
        v.base_addr, v.width, v.height, v.row_bytes, v.depth_raw, v.display
    );
    say!(
        "adt va={:#x} pa={:#x} len={:#x}  boot_flags={:#x}",
        args.device_tree_va,
        args.device_tree_pa().unwrap_or(0),
        args.device_tree_len,
        args.boot_flags
    );
    say!("cmdline: {}", args.command_line);
}

/// Maps the watchdog a fail-loud reboot needs: the one discovery disarmed, else T8132's on an
/// Apple core.
fn reboot_wdt(found: Option<dart_hw::Registers>, args: Option<&AppleBootArgs>) -> Option<dart_hw::Registers> {
    found.or_else(|| {
        let apple = arch::midr_el1() >> 24 & 0xff == 0x61;
        let r = Region { base: wdt::T8132_WDT_FALLBACK, size: 0x30 };
        apple.then(|| dart_hw::Registers::map(r, 0x30, args).ok()).flatten()
    })
}

fn reboot_deadline(t0: u64, target_secs: u64, freq: u64) -> u64 {
    if arch::cntpct().wrapping_sub(t0) >= target_secs * freq { LATE_OVERRUN_SECS } else { target_secs }
}

/// Keep the reserved heartbeat line moving until the stage's deadline from entry.
fn wait_until_and_reboot(t0: u64, target_secs: u64, rgb: (u8, u8, u8)) -> ! {
    let freq = timer_freq();
    let deadline = reboot_deadline(t0, target_secs, freq);
    trace_outcome(t0, deadline as u32);
    if deadline == LATE_OVERRUN_SECS {
        note!("late stage: missed {target_secs} s, reboot at {deadline} s");
        banner(YELLOW);
    } else {
        banner(rgb);
    }
    let mut shown = u64::MAX;
    loop {
        let now = arch::cntpct();
        let elapsed = now.wrapping_sub(t0);
        if elapsed >= deadline * freq {
            flush_log_tail();
            clean();
            reboot();
        }
        let secs = elapsed / freq;
        if secs != shown {
            screen_heartbeat(now, secs, freq);
            shown = secs;
        }
    }
}

/// A nested fault skips the reporter and waits directly for the watchdog.
fn wait_and_reboot(target_secs: u64, report: Option<core::fmt::Arguments>) -> ! {
    // SAFETY: the boot CPU writes this once, on entry.
    let t0 = unsafe { *ENTRY_COUNTER.0.get() }.unwrap_or_else(arch::cntpct);
    let freq = timer_freq();
    let deadline = reboot_deadline(t0, target_secs, freq);
    trace_outcome(t0, deadline as u32);
    if let Some(args) = report {
        let con = log::take_console();
        note!("{args}");
        if let Some(mut con) = con {
            let (r, g, b) = if deadline == LATE_OVERRUN_SECS { YELLOW } else { RED };
            con.stage_banner(r, g, b);
            let h = con.line_height();
            con.set_y((con.height() / h * h).saturating_sub(2 * h));
            con.set_color(0xFF, 0x50, 0x50);
            let _ = con.write_fmt(args);
            con.flush();
        }
        flush_log_tail();
        clean();
    }
    let ticks = deadline * freq;
    while arch::cntpct().wrapping_sub(t0) < ticks {}
    reboot()
}

pub(crate) fn clear_pmu_before_reboot() {
    #[cfg(not(feature = "pmu-ro-only"))]
    // SAFETY: single boot CPU with interrupts masked; take once so a fault cannot recurse.
    if let Some(pmu) = unsafe { (*PMU_BOOT.0.get()).take() } {
        let _ = pmu.clear_boot_state();
    }
}

fn reboot() -> ! {
    // SAFETY: single-threaded.
    if let Some(r) = unsafe { *REBOOT_WDT.0.get() } {
        clear_pmu_before_reboot();
        let _ = wdt::reboot(r);
        let start = arch::cntpct();
        while arch::cntpct().wrapping_sub(start) < timer_freq() {}
    }
    arch::halt()
}

/// Probes read-only `__LINKEDIT` at `end` for an embedded `MKPKRN01` Stage-2 kernel image,
/// verifying header CRC-32 and payload SHA-256 before returning `(kernel_bytes, linkedit_bytes)`.
fn probe_embedded_kernel(
    end: u64,
    args: Option<&AppleBootArgs>,
    mmu_on: bool,
) -> Option<(&'static [u8], u64)> {
    let linkedit_pa = if mmu_on { arch::translate(end, false)? } else { end };
    let hdr_addr = reach(linkedit_pa, EMBEDDED_KERNEL_HEADER_LEN as u64, false, args, mmu_on).addr()?;
    // SAFETY: `reach` verified read accessibility of the 64-byte header inside `__LINKEDIT`.
    let hdr_bytes = unsafe { core::slice::from_raw_parts(hdr_addr as *const u8, EMBEDDED_KERNEL_HEADER_LEN) };
    let hdr = EmbeddedKernelHeader::parse(hdr_bytes)?;
    let linkedit_bytes = hdr.linkedit_bytes()?;
    let total_len = usize::try_from(linkedit_bytes).ok()?;
    let full_addr = reach(linkedit_pa, linkedit_bytes, false, args, mmu_on).addr()?;
    // SAFETY: `reach` verified read accessibility of the full page-aligned `__LINKEDIT` span.
    let linkedit = unsafe { core::slice::from_raw_parts(full_addr as *const u8, total_len) };
    let kernel = extract_embedded_kernel(linkedit)?;
    Some((kernel, linkedit_bytes))
}

/// Prepares, quiesces USB (if active), arms a 30 s hardware watchdog, and enters the embedded Stage-2.
fn launch_embedded_kernel(
    boot: &chainload::Boot,
    kernel: &[u8],
    device: Option<&mut dwc3_hw::Device>,
    status_y: Option<u32>,
) -> Result<(), &'static str> {
    let handoff = boot.prepare(kernel, Region::default(), chainload::Origin::Embedded)?;
    note!("auto-boot: launching embedded Stage-2 ({} bytes)", kernel.len());
    if let Some(y) = status_y {
        status(y, "Auto-booting MakepadOS Stage-2 ...");
    }
    if let Some(dev) = device {
        if let Err(e) = dev.quiesce() {
            note!("auto-boot USB quiesce: {e}");
        }
    }
    // SAFETY: single boot CPU with interrupts masked.
    if let Some(r) = unsafe { *REBOOT_WDT.0.get() } {
        if let Err(e) = wdt::arm(r, AUTO_BOOT_WDT_SECS) {
            note!("auto-boot WDT arm: {e}");
        }
    }
    flush_log_tail();
    clean();
    // SAFETY: USB is quiesced and `handoff` was prepared in disjoint DRAM by `boot.prepare`.
    unsafe { handoff.enter() }
}

#[no_mangle]
pub extern "C" fn stage1_main(boot_args: u64, base: u64, end: u64, old_vbar: u64) -> ! {
    let t0 = arch::cntpct();
    // SAFETY: only the boot CPU enters stage-1.
    unsafe { *ENTRY_COUNTER.0.get() = Some(t0) };
    let el = arch::current_el();
    let mmu_on = arch::mmu_on();
    let apple = arch::midr_el1() >> 24 & 0xff == 0x61;
    // Armed before anything can fault: an early exception or panic still ends in a reboot.
    // SAFETY: single-threaded.
    unsafe { *REBOOT_WDT.0.get() = reboot_wdt(None, None) };
    say!("MakepadOS Apple stage-1 v17  image {base:#x}..{end:#x}");
    say!("VBAR {old_vbar:#x} -> {:#x} (guarded MMIO, set in _start)", arch::vbar());
    dump_registers(el, mmu_on);

    let args = read_boot_args(boot_args);
    let fb = args.as_ref().and_then(|a| a.simple_framebuffer_lenient());
    let fb_reach = match fb {
        Some((f, _)) => reach(f.phys_base, f.size, true, args.as_ref(), mmu_on),
        None => Reach::Unreachable,
    };
    if let Some(((f, guessed), addr)) = fb.zip(fb_reach.addr()) {
        log::set_console(Some(fb::Console::new(addr, &f, mmu_on)));
        let bpp = 8 * f.format.bytes_per_pixel();
        // Logged only: the replay below draws it under the boot banner.
        note!("framebuffer {}x{} {bpp} bpp{}", f.width, f.height, if guessed { " (format guessed)" } else { "" });
    }
    let mut heartbeat_y = 0;
    log::with_console(|con| {
        con.boot_banner();
        con.set_color(0xFF, 0x7A, 0x50);
        let _ = writeln!(con, "MakepadOS Apple stage-1 v17");
        heartbeat_y = con.y();
        con.newline();
        con.set_color(0x98, 0xAE, 0xB8);
    });
    log::replay();
    if let Some(a) = args.as_ref() {
        dump_boot_args(boot_args, a);
        say!("AT probe FB  pa={:#x}: {}", a.video.base_addr, fb_reach.name());
    }

    let mut wdt = None;
    let discover_start = arch::cntpct();
    let mut adt_ok = false;
    let mut wdt_report = wdt::DisarmReport::default();
    let hardware = match args.as_ref() {
        Some(a) => discover(a, mmu_on, &mut wdt, &mut wdt_report, &mut adt_ok),
        None => Err("no boot_args"),
    };
    let discover_ms = elapsed_ms(discover_start);
    if apple && !adt_ok { init_fallback(args.as_ref()); }
    record_boot_meta(adt_ok, fb_reach.addr().is_some());
    trace_word(W_DISCOVER_MS, discover_ms);
    record_wdt(&wdt_report);
    if let Err(e) = hardware {
        say!("ADT: {e}");
    }
    // SAFETY: single-threaded. The ADT's watchdog, now that discovery disarmed it.
    unsafe { *REBOOT_WDT.0.get() = reboot_wdt(wdt, args.as_ref()) };
    if let Ok((bytes, _, _)) = &hardware {
        if wdt_report.ap_wdt_ok() {
            probe_pmu(bytes, args.as_ref());
        } else {
            say!("PMU: skipped (WDT not disarmed)");
            record_pmu_result(None, pmu_boot::PmuStatus::default());
        }
    } else {
        record_pmu_result(None, pmu_boot::PmuStatus::default());
    }
    if let (Ok((_, _, hw)), Some(a)) = (&hardware, args.as_ref()) {
        if a.command_line.split_ascii_whitespace().any(|arg| arg.starts_with("serial=")) {
            log::set_uart(hw.s5l_uart.and_then(|u| dart_hw::Registers::map(u, 0x24, Some(a)).ok()));
        }
    }
    let embedded = probe_embedded_kernel(end, args.as_ref(), mmu_on);
    let linkedit_bytes = embedded.map_or(STAGE1_PAGE_SIZE, |(_, n)| n);
    let embedded_kernel = embedded.map(|(k, _)| k);
    if let Some(k) = embedded_kernel {
        say!("embedded Stage-2 MKPKRN01 verified ({} bytes; auto-boot in {}s unless USB OTA active)", k.len(), AUTO_BOOT_WAIT_SECS);
    }
    let chip = hardware.as_ref().map_or(0, |(_, _, hw)| hw.chip_id);
    let mut fallbacks = [None; 2];
    let (plan, boot, bytes) = match (hardware, args.as_ref()) {
        (Ok((bytes, adt, hw)), Some(a)) => {
            let plan = hw.usb_dfu.and_then(|p| UsbPlan::from_adt(&adt, &p)).or_else(|| {
                // A partial T8132 tree can identify the chip but omit the primary DART binding.
                if apple && chip == 0x8132 {
                    let primary = adt.find_path("/arm-io/usb-drd0");
                    if !primary.is_some_and(|p| p.prop("usb-device-disable").is_some()) {
                        say!("USB: no usable ADT port, using the T8132 usb-drd0 plan");
                        return Some(UsbPlan::T8132_DRD0);
                    }
                }
                None
            });
            let ports = hw.usb_hosts.iter().flatten().filter(|p| !p.device_disabled);
            if chip == 0x8132 {
                for (slot, rear) in fallbacks.iter_mut().zip([UsbPlan::T8132_DRD1, UsbPlan::T8132_DRD3]) {
                    *slot = ports.clone().find(|p| p.dwc3.base == rear.dwc3.base).and_then(|p| UsbPlan::from_adt(&adt, p));
                }
            } else {
                for (slot, rear) in fallbacks.iter_mut().zip(ports.filter_map(|p| UsbPlan::from_adt(&adt, p))) {
                    *slot = Some(rear);
                }
            }
            let base_pa = if mmu_on { arch::translate(base, false).unwrap_or(base) } else { base };
            let stage1_size = (end - base).saturating_add(linkedit_bytes);
            let boot = chainload::Boot { args: a, adt, hw, stage1: Region { base: base_pa, size: stage1_size }, args_addr: boot_args };
            (plan, Some(boot), bytes)
        }
        _ if apple => {
            say!("USB: no usable ADT, using the T8132 rear ports");
            fallbacks = [Some(UsbPlan::T8132_DRD1), Some(UsbPlan::T8132_DRD3)];
            (Some(UsbPlan::T8132_DRD0), None, &[][..])
        }
        _ => (None, None, &[][..]),
    };
    log::with_console(|c| {
        // Reserve both USB status lines above the solid stage banner.
        c.set_y(c.y().min(c.banner_y().saturating_sub(2 * c.line_height())));
        c.clear_line();
    });
    let start = |p, history| {
        let device = match &boot {
            Some(boot) => dwc3_hw::Device::start(p, Some(boot), bytes, chip, wdt, wdt_report.ap_wdt_ok(), args.as_ref(), history),
            None => dwc3_hw::Device::start_telemetry_only(p, chip, wdt, wdt_report.ap_wdt_ok(), args.as_ref(), history),
        }?;
        trace_word(W_OUTCOME, IN_PROGRESS | UNCFG_REBOOT_SECS as u32);
        Ok(device)
    };
    let Some(plan) = plan else {
        say!("USB offline (no plan)");
        if let (Some(b), Some(k)) = (boot.as_ref(), embedded_kernel) {
            if let Err(e) = launch_embedded_kernel(b, k, None, None) {
                say!("auto-boot failed: {e}");
            }
        }
        log::with_console(|c| c.set_y(heartbeat_y));
        wait_until_and_reboot(t0, FATAL_REBOOT_SECS, RED);
    };
    let started: Result<_, StartError> = start(plan, History::default());
    match &started {
        Ok(_) => {
            say!("USB MAKEPAD1 listening");
            if let Some(b) = &boot {
                match b.arena() {
                    Ok(a) => note!("hotload ready: arena {:#x}..{:#x} ({} reserved)", a.base, a.base + a.size, b.hw.reserved.len()),
                    Err(e) => note!("{e}"),
                }
            }
        }
        Err(e) => say!("USB offline ({}): {}", e.stage.name(), e.msg),
    }
    let status_y = log::with_console(|c| {
        let y = c.y();
        c.set_y(heartbeat_y);
        y
    });
    match started {
        Ok(device) => {
            banner(GREEN);
            heartbeat(t0, status_y, device, plan, fallbacks, boot.as_ref().zip(embedded_kernel), start)
        }
        Err(e) => {
            if let (Some(b), Some(k)) = (boot.as_ref(), embedded_kernel) {
                if let Err(be) = launch_embedded_kernel(b, k, None, status_y) {
                    say!("auto-boot failed: {be}");
                }
            }
            wait_until_and_reboot(t0, u64::from(e.stage.code()), e.stage.banner_rgb())
        }
    }
}

fn record_pmu_result(spec: Option<pmu_boot::PmuSpec>, s: pmu_boot::PmuStatus) {
    record_pmu(pmu_boot::encode_pmu_status(spec, cfg!(feature = "pmu-ro-only"), s),
        s.before.map_or(u32::MAX, pmu_boot::BootRegs::to_le_word),
        s.after.map_or(u32::MAX, pmu_boot::BootRegs::to_le_word));
}

struct PmuLabel(pmu_boot::PmuSpec);
impl core::fmt::Display for PmuLabel {
    fn fmt(&self, f: &mut core::fmt::Formatter) -> core::fmt::Result {
        let s = self.0;
        let mode = if cfg!(feature = "pmu-ro-only") { " ro" } else { "" };
        write!(f, "PMU {}{mode} spmi={:#x} sid={:#x} leg={:#x}",
            s.hw_name(), s.spmi.base, s.sid, s.leg_scrpad)
    }
}

struct PmuDiagnostics<'a> {
    fault: Option<(u16, &'a [u8])>,
    flag: Option<wdt::PanicFlag>,
}
impl core::fmt::Display for PmuDiagnostics<'_> {
    fn fmt(&self, f: &mut core::fmt::Formatter) -> core::fmt::Result {
        if let Some((addr, bytes)) = self.fault {
            write!(f, " fault_log@{addr:#x}[{}]:", bytes.len())?;
            for byte in bytes { write!(f, " {byte:02x}")?; }
        }
        if let Some(flag) = &self.flag {
            write!(f, " wdt_pflag@{:#x}={:#x}(b{}={})", flag.pa, flag.value, flag.bit, flag.is_set() as u8)?;
        }
        Ok(())
    }
}

fn probe_pmu(bytes: &[u8], args: Option<&AppleBootArgs>) {
    let root = adt::root(bytes);
    let io = root.child("arm-io", 0);
    let spec = io.and_then(|io| pmu_boot::parse_adt(root, io));
    let flag = io.and_then(|io| wdt::read_panic_flag(root, io, args));
    let mut status = pmu_boot::PmuStatus {
        wdt_panic_flag: flag.as_ref().map(wdt::PanicFlag::is_set), ..Default::default()
    };
    let mut fault_buf = [0; 16];
    let mut diag = PmuDiagnostics { fault: None, flag };
    if let Some(spec) = spec {
        if let Some(pmu) = pmu_boot::PmuBoot::open(spec, args) {
            status.attempted = true;
            sample_pmu(pmu, &mut status);
            if let Some((addr, _)) = spec.fault_log {
                if let Some(n) = pmu.read_fault_log(&mut fault_buf) {
                    diag.fault = Some((addr, &fault_buf[..n]));
                } else {
                    status.spmi_err = true;
                }
            }
        } else {
            say!("{}: unavailable (SPMI mapping)", PmuLabel(spec));
        }
    } else {
        say!("PMU: unavailable (ADT)");
    }
    record_pmu_result(spec, status);
    if diag.fault.is_some() || diag.flag.is_some() { note!("PMU{diag}"); }
}

#[cfg(feature = "pmu-ro-only")]
fn sample_pmu(pmu: pmu_boot::PmuBoot, status: &mut pmu_boot::PmuStatus) {
    let label = PmuLabel(pmu.spec());
    match pmu.read_boot_regs() {
        Ok(b) => {
            status.before = Some(b);
            say!("{label}: dbg={:#04x} stg={:#04x} err={:#04x}(fail={} panic={}) estg={:#04x}",
                b.boot_debug, b.boot_stage, b.error_counts, b.fail_count(), b.panic_count(), b.error_stage);
        }
        Err(e) => { status.spmi_err = true; say!("{label}: err ({e})"); }
    }
}

#[cfg(not(feature = "pmu-ro-only"))]
fn sample_pmu(pmu: pmu_boot::PmuBoot, status: &mut pmu_boot::PmuStatus) {
    // SAFETY: only the boot CPU publishes this handle, after the WDT and ADT checks.
    unsafe { *PMU_BOOT.0.get() = Some(pmu) };
    let label = PmuLabel(pmu.spec());
    match pmu.clear_boot_state() {
        Ok((b, a)) => {
            status.before = Some(b);
            status.after = Some(a);
            let ok = a.verified_clear_from(b);
            let dbg = if a.boot_debug == b.boot_debug {
                format_args!("{:#04x}", b.boot_debug)
            } else {
                format_args!("{:#04x}->{:#04x}!", b.boot_debug, a.boot_debug)
            };
            say!("{label}: dbg={dbg} stg={:#04x}->{:#04x} err={:#04x}->{:#04x}(fail={}->{} panic={}->{}) estg={:#04x}->{:#04x} ok={ok}",
                b.boot_stage, a.boot_stage, b.error_counts, a.error_counts, b.fail_count(), a.fail_count(),
                b.panic_count(), a.panic_count(), b.error_stage, a.error_stage);
        }
        Err(e) => {
            status.spmi_err = true;
            status.before = pmu.initial_sample();
            say!("{label}: err ({e})");
        }
    }
}

fn discover(
    args: &AppleBootArgs,
    mmu_on: bool,
    reboot: &mut Option<dart_hw::Registers>,
    report: &mut wdt::DisarmReport,
    adt_ok: &mut bool,
) -> dart_hw::Result<(&'static [u8], AdtView<'static>, AdtHardwareSummary)> {
    let len = u64::from(args.device_tree_len);
    let probe = args
        .device_tree_pa()
        .filter(|_| len != 0)
        .map(|p| reach(p, len, false, Some(args), mmu_on))
        .unwrap_or(Reach::Unreachable);
    say!("AT probe ADT pa={:#x}: {}", args.device_tree_pa().unwrap_or(0), probe.name());
    let Some(addr) = probe.addr().filter(|&p| p != 0) else {
        say!(
            "AT probe WDT pa={:#x}: {} (chip unknown: left armed)",
            wdt::T8132_WDT_FALLBACK,
            reach(wdt::T8132_WDT_FALLBACK, 0x30, true, Some(args), mmu_on).name()
        );
        return Err("ADT unmapped");
    };
    // Firmware owns this immutable span. Placement excludes it throughout our lifetime.
    let bytes = unsafe { core::slice::from_raw_parts(addr as *const u8, len as usize) };
    // Keep Boot #1's bounded prefix reader until all watchdogs are disarmed.
    // Full validation may reject an unrelated property later in the tree.
    let root = adt::root(bytes);
    say!("ADT compatible: {}", AdtStr(root.prop("compatible").unwrap_or(b"")));
    say!(
        "ADT model: {}  target-type: {}",
        AdtStr(root.prop("model").unwrap_or(b"")),
        AdtStr(root.prop("target-type").unwrap_or(b""))
    );
    let chosen = root.child("chosen", 0);
    let chip = chosen.and_then(|n| cell(n.prop("chip-id")?));
    let board = chosen.and_then(|n| cell(n.prop("board-id")?));
    // chainload.rs compares the text up to the first NUL.
    let firmware = chosen.and_then(|n| n.prop("firmware-version")).map(|v| v.split(|b| *b == 0).next().unwrap_or(v));
    match (chip, board) {
        (Some(c), Some(b)) => say!("/chosen/chip-id: {c:#x}  board-id: {b:#x}"),
        (Some(c), None) => say!("/chosen/chip-id: {c:#x}  board-id: absent"),
        (None, Some(b)) => say!("/chosen/chip-id: absent  board-id: {b:#x}"),
        (None, None) => say!("/chosen/chip-id: absent  board-id: absent"),
    }
    say!("/chosen/firmware-version: {}", firmware.map_or(AdtStr(b"absent"), AdtStr));
    if let Some(io) = root.child("arm-io", 0).filter(|n| enabled(*n)) {
        let complete = io.children(1, |node| {
            if node.name().starts_with(b"wdt") && enabled(node) {
                let name = core::str::from_utf8(node.name()).unwrap_or("wdt?");
                if let Some(spec) = wdt::parse_node(root, io, node) {
                    report.record_adt(name, wdt::disarm_node(spec, name, Some(args), mmu_on, reboot));
                } else {
                    say!("WDT {name}: invalid ADT node");
                    report.all_ok = false;
                }
            }
            true
        });
        if complete.is_none() { report.all_ok = false; }
    }
    if report.found == 0 && chip == Some(0x8132) {
        let spec = wdt::NodeSpec { reg0: Region { base: wdt::T8132_WDT_FALLBACK, size: 0x30 },
            wdt_version: 0, ap_deadline: None, ap_config: None };
        report.record_fallback(wdt::disarm_node(spec, "wdt (fallback)", Some(args), mmu_on, reboot));
    }
    if report.found == 0 && chip != Some(0x8132) {
        say!(
            "AT probe WDT pa={:#x}: {} (chip unknown: left armed)",
            wdt::T8132_WDT_FALLBACK,
            reach(wdt::T8132_WDT_FALLBACK, 0x30, true, Some(args), mmu_on).name()
        );
    }
    let adt = AdtView::parse(bytes).map_err(|_| "invalid ADT")?;
    *adt_ok = true;
    init_trace(&adt, args);
    let hw = adt.summarize().map_err(|_| "ADT hardware summary invalid")?;
    if let Some(a) = hw.aic {
        say!("AIC at {:#x}  dies {}", a.registers.base, hw.die_count);
    } else {
        say!("AIC absent");
    }
    say!(
        "UART S5L={:#x} dockchannel={:#x}",
        hw.s5l_uart.map_or(0, |r| r.base),
        hw.dockchannel_uart.map_or(0, |r| r.base)
    );
    if let Some(p) = hw.usb_dfu {
        say!("USB-DRD={:#x} DART={:#x} SID={}", p.dwc3.base, p.dart.map_or(0, |r| r.base), p.dart_sid);
    } else {
        say!("USB-DRD/DART absent or ambiguous");
    }
    say!("memory-map: {} reserved regions", hw.reserved.as_slice().len());
    Ok((bytes, adt, hw))
}

pub fn timer_freq() -> u64 {
    match arch::cntfrq_el0() {
        0 => DEFAULT_CNTFRQ,
        hz => hz,
    }
}

/// Shows `msg` on the USB status line of the screen, keeping the text cursor where it was.
fn status(status_y: u32, msg: &str) {
    log::with_console(|c| {
        let y = c.y();
        c.set_y(status_y);
        c.clear_line();
        let _ = writeln!(c, "{msg}");
        c.set_y(y);
    });
}

fn screen_heartbeat(now: u64, secs: u64, freq: u64) {
    log::with_console(|c| {
        let y = c.y();
        c.clear_line();
        c.set_color(0xFF, 0xD0, 0x40);
        let _ = write!(c, "heartbeat t={secs:>6} s  CNTPCT_EL0={now:#x}  CNTFRQ_EL0={freq}");
        c.flush();
        c.set_y(y);
    });
}

/// Keep the final fault evidence stable until the independent watchdog samples it.
fn wait_on_poll_fault(t0: u64, status_y: Option<u32>, message: &str) -> ! {
    if let Some(y) = status_y { status(y, message); }
    banner(WHITE);
    note!("USB fault: {message}");
    trace_outcome(t0, POLL_FAULT_SECS as u32);
    flush_log_tail();
    clean();
    if !CAPTURE_SOCD_ON_UNCFG { wait_until_and_reboot(t0, POLL_FAULT_SECS, WHITE); }
    loop {
        usb_phy::delay_us(1_000_000);
        trace_word(W_FINAL_MS, elapsed_ms(t0));
        clean();
    }
}

fn poll_fault(device: &mut dwc3_hw::Device, t0: u64, status_y: Option<u32>, (kind, msg): PollError, resyncs: u8, switches: u8) -> ! {
    device.log_status();
    trace_outcome(t0, POLL_FAULT_SECS as u32);
    if let Err(e) = device.quiesce() { note!("USB fault quiesce: {e}"); }
    device.trace_stats(kind, resyncs, switches);
    wait_on_poll_fault(t0, status_y, msg)
}

/// Keep a port with host traffic through its enumeration window. Once configured it stays live.
/// When an embedded Stage-2 kernel (`MKPKRN01`) is present, auto-boots it after `AUTO_BOOT_WAIT_SECS`
/// unless a USB-C host sends `MAKEPAD1` OTA traffic first.
fn heartbeat<'a>(
    t0: u64, status_y: Option<u32>, mut device: dwc3_hw::Device<'a>, primary: UsbPlan, fallbacks: [Option<UsbPlan>; 2],
    mut auto_boot: Option<(&'a chainload::Boot<'a>, &'static [u8])>,
    start: impl Fn(UsbPlan, History) -> Result<dwc3_hw::Device<'a>, StartError>,
) -> ! {
    let freq = timer_freq();
    let auto_boot_t0 = arch::cntpct();
    let mut active_base = primary.dwc3.base;
    let mut primary_history = History::default();
    let (mut resyncs, mut switches) = (0u8, 0u8);
    let mut next_fallback = 0;
    let mut configured = false;
    let mut capturing = false;
    let mut capture_xray = false;
    let mut shown = u64::MAX;
    loop {
        let now = arch::cntpct();
        let secs = now.wrapping_sub(t0) / freq;
        if let Err(fault) = device.poll() { poll_fault(&mut device, t0, status_y, fault, resyncs, switches); }
        if auto_boot.is_some() {
            if device.saw_ota_activity() {
                auto_boot = None;
                note!("USB OTA override: staying in MAKEPAD1 hotload mode");
            } else if now.wrapping_sub(auto_boot_t0) >= AUTO_BOOT_WAIT_SECS * freq {
                if let Some((boot, kernel)) = auto_boot.take() {
                    if let Err(e) = launch_embedded_kernel(boot, kernel, Some(&mut device), status_y) {
                        note!("auto-boot failed ({e}); staying in USB MAKEPAD1 mode");
                    }
                }
            }
        }
        if !configured && device.configured() {
            configured = true;
            capturing = false;
            trace_outcome(t0, CONFIGURED);
        }
        let mut next = None;
        if !configured && !capturing {
            if secs >= UNCFG_REBOOT_SECS {
                if !CAPTURE_SOCD_ON_UNCFG {
                    device.log_status();
                    trace_outcome(t0, UNCFG_REBOOT_SECS as u32);
                    let _ = device.quiesce();
                    reboot();
                }
                capturing = true;
                note!("USB unconfigured at {secs}s: capturing the primary port");
                if active_base != primary.dwc3.base { next = Some(primary); }
            } else if secs >= PRIMARY_PORT_WINDOW_SECS {
                let slot = ((secs - PRIMARY_PORT_WINDOW_SECS) / FALLBACK_PORT_WINDOW_SECS) as usize;
                if slot >= next_fallback && !device.saw_host() {
                    next_fallback = slot + 1;
                    next = fallbacks[slot];
                }
            } else if primary.dwc3.base == UsbPlan::T8132_DRD0.dwc3.base && !device.saw_host()
                && resyncs < 2 && secs >= 20 + 16 * u64::from(resyncs)
            {
                resyncs += 1;
                if let Err(e) = device.resync_usb2_phy() { poll_fault(&mut device, t0, status_y, (FaultKind::Resync, e), resyncs, switches); }
            }
        }
        if let Some(plan) = next.filter(|p| p.dwc3.base != active_base) {
            device.log_status();
            if let Err(e) = device.quiesce() {
                device.trace_stats(FaultKind::Quiesce, resyncs, switches);
                wait_on_poll_fault(t0, status_y, e);
            }
            if active_base == primary.dwc3.base { primary_history = device.history; }
            switches += 1;
            let returning = plan.dwc3.base == primary.dwc3.base;
            let history = if returning { primary_history } else { History::default() };
            let mut result = start(plan, history);
            active_base = plan.dwc3.base;
            if let Err(e) = result {
                note!("USB {} offline ({}): {}", plan.label, e.stage.name(), e.msg);
                // After a clean rollback, listen on primary until the next window.
                if !returning && e.msg != dwc3_hw::DMA_STOP_FAILED {
                    switches += 1;
                    result = start(primary, primary_history);
                    active_base = primary.dwc3.base;
                }
            }
            let halt_timeouts = device.halt_timeouts;
            device = result.unwrap_or_else(|e| {
                trace_word(W_POLL, FaultKind::Start as u32 | (u32::from(resyncs) << 8) | (u32::from(switches) << 16)
                    | (u32::from(halt_timeouts.min(15)) << 28));
                note!("USB start failed at {}", e.stage.name());
                wait_on_poll_fault(t0, status_y, e.msg)
            });
            device.halt_timeouts = halt_timeouts;
        }
        if let Some(msg) = device.take_notice() {
            note!("{msg}");
            if let Some(y) = status_y { status(y, msg); }
        } else if secs != shown {
            device.console_heartbeat(secs);
        }
        if secs != shown {
            device.trace_stats(FaultKind::None, resyncs, switches);
            if capturing {
                if !capture_xray && secs >= UNCFG_REBOOT_SECS + 3 {
                    capture_xray = true;
                    device.log_xray();
                } else {
                    device.snapshot();
                }
                trace_outcome(t0, UNCFG_REBOOT_SECS as u32);
                flush_log_tail();
                clean();
            }
            screen_heartbeat(now, secs, freq);
            shown = secs;
        }
    }
}

/// Logs a fatal report, leaving the red diagnostic visible until the framebuffer deadline.
fn fatal(args: core::fmt::Arguments) -> ! {
    // SAFETY: single-threaded; the main path does not run again after this.
    let first = unsafe { !core::mem::replace(&mut *FATAL.0.get(), true) };
    wait_and_reboot(FATAL_REBOOT_SECS, first.then_some(args))
}

#[no_mangle]
pub extern "C" fn stage1_exception(kind: u64) -> ! {
    let (esr, elr, far) = if arch::current_el() == 2 {
        (arch::esr_el2(), arch::elr_el2(), arch::far_el2())
    } else {
        (arch::esr_el1(), arch::elr_el1(), arch::far_el1())
    };
    trace_word(W_ISR, arch::isr_el1() as u32);
    trace_word(W_ESR, esr as u32);
    trace_word(W_ELR, elr as u32);
    fatal(format_args!("EXCEPTION vector {kind} ESR={esr:#x} ELR={elr:#x} FAR={far:#x}"))
}

#[panic_handler]
fn panic(info: &core::panic::PanicInfo) -> ! {
    fatal(format_args!("PANIC {info}"))
}
