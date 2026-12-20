//! Firmware diagnostic RAM: 72 little-endian words followed by the boot log's last 504 bytes.
use crate::{arch, dart_hw::Registers, elapsed_ms, log, usb_phy::StartStage, Racy, Region};
use core::{cell::UnsafeCell, fmt::{self, Write}};
use makepad_os_apple_core::{apple_adt::AdtView, apple_boot_args::AppleBootArgs};

const TRACE_BYTES: u32 = 0x318;
const TABLE_WORDS: usize = 72;
const LOG_BYTES: usize = TRACE_BYTES as usize - TABLE_WORDS * 4;
pub const IN_PROGRESS: u32 = 1 << 31;
pub const CONFIGURED: u32 = 0x4346_4731;

const W_MAGIC: usize = 0;
pub const W_OUTCOME: usize = 1;
const W_BOOT: usize = 2;
const W_CNTFRQ: usize = 3;
pub const W_DISCOVER_MS: usize = 4;
pub const W_GBUSERR_LO: usize = 5;
pub const W_GBUSERR_HI: usize = 6;
pub const W_AXI2AF_PRE: usize = 7;
pub const W_AXI2AF_POST: usize = 8;
pub const W_DWC3_BASE: usize = 9;
pub const W_PMGR_FINAL: usize = 10;
pub const W_GSBUSCFG0: usize = 13;
pub const W_GSBUSCFG1: usize = 14;
pub const W_FAB_TUNABLES: usize = 15; // LIOA count, DART count, LLT TCR, BLK TCR
pub const W_SPMI_STATUS: usize = 16;
pub const W_SPMI_R0_RSP: usize = 17;
pub const W_SPMI_R0_DATA: usize = 18;
pub const W_DART_EMASK_PRE: usize = 19;
pub const W_DRDCFG_20: usize = 20;
pub const W_DART_BOUNDS_PRE: usize = 21;
pub const W_DART_BOUNDS_POST: usize = 22;
pub const W_DART_LO: usize = 23;
pub const W_DART_HI: usize = 24;
pub const W_PHY_POST: usize = 25; // USBCTL, CTL, SIG, MISCTUNE
pub const W_ATCCMN: usize = 29;
pub const W_DSTS_RUN: usize = 30;
pub const W_DSTS_RUN2: usize = 31;
pub const W_PIPE_PRE: usize = 32;
pub const W_PIPE_POST: usize = 33;
pub const W_PIPE_44: usize = 34;
pub const W_GSNPSID: usize = 35;
pub const W_GHWPARAMS3: usize = 36; // followed by GCTL, GUSB2PHYCFG0, GUSB3PIPECTL0, DCFG
pub const W_DCTL: usize = 41;
pub const W_DSTS_START: usize = 42;
pub const W_DSTS_LIVE: usize = 43;
pub const W_DART_PARAMS3: usize = 44;
pub const W_IOVA_BASE_HI: usize = 45;
pub const W_DART_ENABLE: usize = 46;
const W_DART_ERROR: usize = 47; // followed by the fault address low/high
pub const W_POLL: usize = 50;
pub const W_EVENTS: usize = 51;
const W_FIRST_EVENT: usize = 52;
pub const W_GSTS: usize = 56;
pub const W_GDBGFIFO: usize = 57;
pub const W_GDBGBMU: usize = 58;
pub const W_GDBGLSP: usize = 59;
pub const W_ISR: usize = 60;
pub const W_ESR: usize = 61;
pub const W_ELR: usize = 62;
pub const W_FINAL_MS: usize = 63;
pub const W_WDT_STATUS: usize = 64;
pub const W_AP_WDT_DEADLINE_PRE: usize = 65;
pub const W_AP_WDT_DEADLINE_POST: usize = 66;
pub const W_AP_WDT_CFG_PRE: usize = 67;
pub const W_AP_WDT_CFG_POST: usize = 68;
pub const W_PMU_STATUS: usize = 69;
pub const W_PMU_BEFORE: usize = 70;
pub const W_PMU_AFTER: usize = 71;
const _: () = {
    assert!(TABLE_WORDS == 72 && W_PMU_AFTER == TABLE_WORDS - 1);
    assert!(LOG_BYTES == 504 && LOG_BYTES % 4 == 0);
};

pub fn record_pmu(status: u32, before: u32, after: u32) {
    trace_word(W_PMU_BEFORE, before);
    trace_word(W_PMU_AFTER, after);
    trace_word(W_PMU_STATUS, status);
}

pub fn record_wdt(r: &crate::wdt::DisarmReport) {
    trace_word(W_WDT_STATUS, r.status_word());
    trace_word(W_AP_WDT_DEADLINE_PRE, r.primary.ap_deadline.before);
    trace_word(W_AP_WDT_DEADLINE_POST, r.primary.ap_deadline.after);
    trace_word(W_AP_WDT_CFG_PRE, r.primary.ap_config.before);
    trace_word(W_AP_WDT_CFG_POST, r.primary.ap_config.after);
}

static TRACE_RAM: Racy<Option<Registers>> = Racy(UnsafeCell::new(None));
fn window() -> Option<Registers> {
    // SAFETY: only the boot CPU publishes this window, with interrupts masked.
    unsafe { *TRACE_RAM.0.get() }
}

pub fn trace_word(idx: usize, val: u32) {
    if let Some(r) = window() {
        if idx < TABLE_WORDS && idx * 4 < r.len() as usize {
            let _ = r.write(idx as u32 * 4, val);
        }
    }
}
pub fn trace_milestone(stage: StartStage) { trace_word(W_OUTCOME, IN_PROGRESS | stage.code()); }
pub fn trace_outcome(t0: u64, code: u32) {
    trace_word(W_OUTCOME, code);
    trace_word(W_FINAL_MS, elapsed_ms(t0));
}

fn init(region: Region, args: Option<&AppleBootArgs>) {
    let len = region.size.min(u64::from(TRACE_BYTES)) as u32 & !3;
    let Ok(r) = Registers::map(region, len, args) else { return };
    if len < 64 || r.read(0).is_err() { return; }
    // SAFETY: single boot CPU, after a guarded read succeeded.
    unsafe { *TRACE_RAM.0.get() = Some(r) };
    for off in (0..len).step_by(4) { let _ = r.write(off, 0); }
    trace_word(W_MAGIC, 0x4d4b_5043);
    record_pmu((cfg!(feature = "pmu-ro-only") as u32) << 5, u32::MAX, u32::MAX);
}

pub fn init_trace(adt: &AdtView, args: &AppleBootArgs) {
    if let Some(region) = adt.socd_trace_ram() { init(region, Some(args)); }
}
pub fn init_fallback(args: Option<&AppleBootArgs>) {
    init(Region { base: 0x3_8de6_6014, size: TRACE_BYTES.into() }, args);
}

pub fn record_boot_meta(adt_ok: bool, has_fb: bool) {
    let flags = (u32::from(arch::mmu_on()) << 8) | (u32::from(adt_ok) << 1) | u32::from(has_fb);
    trace_word(W_BOOT, ((arch::current_el() as u32) << 16) | flags);
    trace_word(W_CNTFRQ, arch::cntfrq_el0() as u32);
}

// Keep the primary port's first events, fault and running sample across fallback windows.
#[derive(Clone, Copy, Default)]
pub struct History {
    pub popped: u16,
    events: [u32; 4],
    fault: Option<[u32; 3]>,
    pub bus_err: Option<[u32; 2]>,
    dart_pre: Option<[u32; 2]>,
    pub run_dsts: Option<[u32; 2]>,
}
impl History {
    pub fn begin_port(&self, base: u64) {
        for i in W_GBUSERR_LO..W_ISR { trace_word(i, 0); }
        trace_word(W_DWC3_BASE, base as u32);
        for (i, &v) in self.events.iter().take(usize::from(self.popped)).enumerate() {
            trace_word(W_FIRST_EVENT + i, v);
        }
        if let Some(words) = self.fault { Self::trace_fault(words); }
        if let Some(words) = self.bus_err { Self::trace_bus_error(words); }
        if let Some(words) = self.dart_pre { Self::trace_dart_pre(words); }
        if let Some(pair) = self.run_dsts { Self::trace_run(pair); }
        trace_word(W_EVENTS, u32::from(self.popped));
    }
    fn trace_run([first, second]: [u32; 2]) {
        trace_word(W_DSTS_RUN, first);
        trace_word(W_DSTS_RUN2, second);
    }
    pub fn record_run(&mut self, pair: [u32; 2]) {
        self.run_dsts = Some(pair);
        Self::trace_run(pair);
    }
    pub fn event(&mut self, word: u32) {
        if let Some(slot) = self.events.get_mut(usize::from(self.popped)) {
            *slot = word;
            trace_word(W_FIRST_EVENT + usize::from(self.popped), word);
        }
        self.popped = self.popped.saturating_add(1);
    }
    fn trace_fault(words: [u32; 3]) {
        for (i, w) in words.into_iter().enumerate() { trace_word(W_DART_ERROR + i, w); }
    }
    pub fn record_first_dart_fault(&mut self, error: u32, lo: u32, hi: u32) -> bool {
        const FLAG: u32 = 1 << 31;
        if self.fault.is_some_and(|[prev, ..]| prev & FLAG != 0 || error & FLAG == 0) { return false; }
        let words = [error, lo, hi];
        self.fault = Some(words);
        Self::trace_fault(words);
        true
    }
    fn trace_bus_error([lo, hi]: [u32; 2]) {
        trace_word(W_GBUSERR_LO, lo);
        trace_word(W_GBUSERR_HI, hi);
    }
    pub fn record_first_bus_error(&mut self, lo: u32, hi: u32) {
        if self.bus_err.is_none() {
            self.bus_err = Some([lo, hi]);
            Self::trace_bus_error([lo, hi]);
        }
    }
    fn trace_dart_pre([bounds, emask]: [u32; 2]) {
        trace_word(W_DART_BOUNDS_PRE, bounds);
        trace_word(W_DART_EMASK_PRE, emask);
    }
    pub fn record_first_dart_pre(&mut self, bounds: u32, emask: u32) {
        if self.dart_pre.is_none() {
            self.dart_pre = Some([bounds, emask]);
            Self::trace_dart_pre([bounds, emask]);
        }
    }
}

// USB retains the first 4 KiB. On the first clipped line, seed the circular tail with the
// preceding bytes, then append that whole line and every subsequent one for the recorder.
struct LogTail { bytes: [u8; LOG_BYTES], next: usize }
static OVERFLOW: Racy<Option<LogTail>> = Racy(UnsafeCell::new(None));
impl Write for LogTail {
    fn write_str(&mut self, s: &str) -> fmt::Result {
        for &b in s.as_bytes() {
            self.bytes[self.next] = b;
            self.next = (self.next + 1) % LOG_BYTES;
        }
        Ok(())
    }
}
pub fn append_log_line(before: usize, args: fmt::Arguments<'_>) {
    // SAFETY: single boot CPU; the boot log has finished formatting this line.
    let overflow = unsafe { &mut *OVERFLOW.0.get() };
    let tail = overflow.get_or_insert_with(|| {
        let mut bytes = [0; LOG_BYTES];
        let n = before.min(LOG_BYTES);
        log::copy(before - n, &mut bytes[..n]);
        LogTail { bytes, next: n % LOG_BYTES }
    });
    let _ = writeln!(tail, "{args}");
}

pub fn flush_log_tail() {
    let Some(r) = window() else { return };
    let bytes = (r.len() as usize).saturating_sub(TABLE_WORDS * 4);
    if bytes == 0 { return; }
    let mut tail = [0; LOG_BYTES];
    // SAFETY: single boot CPU, outside the log writer.
    if let Some(log) = unsafe { &*OVERFLOW.0.get() } {
        for (i, dst) in tail[..bytes].iter_mut().enumerate() {
            *dst = log.bytes[(log.next + LOG_BYTES - bytes + i) % LOG_BYTES];
        }
    } else {
        log::copy(log::len().saturating_sub(bytes), &mut tail[..bytes]);
    }
    for (i, chunk) in tail[..bytes].chunks_exact(4).enumerate() {
        let _ = r.write(((TABLE_WORDS + i) * 4) as u32, u32::from_le_bytes([chunk[0], chunk[1], chunk[2], chunk[3]]));
    }
}
pub fn clean() {
    if let Some(r) = window() {
        if arch::mmu_on() { arch::clean_dcache(r.base(), r.len() as usize); } else { arch::dsb(); }
    }
}
