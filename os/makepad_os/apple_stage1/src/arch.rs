//! The only hardware access of stage-1: system-register reads, `AT` probes, cache cleaning and
//! aligned 16/32/64-bit stores. Translation and system-control registers are read, never
//! written; `_start` (entry.rs) sets VBAR.
use core::arch::asm;

macro_rules! sysreg {
    ($($name:ident => $reg:literal),* $(,)?) => {$(
        #[inline(always)]
        pub fn $name() -> u64 {
            let v: u64;
            // SAFETY: reading this register has no side effects at the EL the caller checked.
            unsafe { asm!(concat!("mrs {}, ", $reg), out(reg) v, options(nomem, nostack, preserves_flags)) };
            v
        }
    )*};
}

// Readable at EL1 and EL2.
sysreg! {
    sctlr_el1 => "sctlr_el1", tcr_el1 => "tcr_el1", ttbr0_el1 => "ttbr0_el1", ttbr1_el1 => "ttbr1_el1",
    vbar_el1 => "vbar_el1", mpidr_el1 => "mpidr_el1", midr_el1 => "midr_el1",
    id_aa64pfr1_el1 => "id_aa64pfr1_el1", cntfrq_el0 => "cntfrq_el0", ctr_el0 => "ctr_el0",
    esr_el1 => "esr_el1", elr_el1 => "elr_el1", far_el1 => "far_el1", isr_el1 => "isr_el1", daif => "daif",
}

// Only valid when `current_el() == 2`.
sysreg! {
    sctlr_el2 => "sctlr_el2", hcr_el2 => "hcr_el2", vbar_el2 => "vbar_el2",
    esr_el2 => "esr_el2", elr_el2 => "elr_el2", far_el2 => "far_el2",
}

pub fn current_el() -> u64 {
    let v: u64;
    // SAFETY: CurrentEL is readable at every EL above 0.
    unsafe { asm!("mrs {}, CurrentEL", out(reg) v, options(nomem, nostack, preserves_flags)) };
    (v >> 2) & 3
}

pub fn cntpct() -> u64 {
    let v: u64;
    // SAFETY: the counter is readable at EL1/EL2; the isb orders it after earlier instructions.
    unsafe { asm!("isb", "mrs {}, cntpct_el0", out(reg) v, options(nomem, nostack, preserves_flags)) };
    v
}

/// The current EL's VBAR (0 above EL2).
pub fn vbar() -> u64 {
    match current_el() {
        2 => vbar_el2(),
        1 => vbar_el1(),
        _ => 0,
    }
}

/// The translation regime's SCTLR (`SCTLR_EL2` at EL2).
pub fn sctlr() -> u64 {
    if current_el() == 2 { sctlr_el2() } else { sctlr_el1() }
}

pub fn mmu_on() -> bool {
    sctlr() & 1 != 0
}

/// `AT S1E{1,2}{R,W}` on `va`: the physical address it reaches, or `None` when the stage-1
/// walk faults (`PAR_EL1.F`) or the EL has no such instruction.
pub fn translate(va: u64, write: bool) -> Option<u64> {
    let par: u64;
    // SAFETY: AT only fills PAR_EL1; the EL is checked so the instruction exists.
    unsafe {
        match (current_el(), write) {
            (2, true) => asm!("at s1e2w, {va}", "isb", "mrs {par}, par_el1", va = in(reg) va, par = out(reg) par, options(nostack)),
            (2, false) => asm!("at s1e2r, {va}", "isb", "mrs {par}, par_el1", va = in(reg) va, par = out(reg) par, options(nostack)),
            (1, true) => asm!("at s1e1w, {va}", "isb", "mrs {par}, par_el1", va = in(reg) va, par = out(reg) par, options(nostack)),
            (1, false) => asm!("at s1e1r, {va}", "isb", "mrs {par}, par_el1", va = in(reg) va, par = out(reg) par, options(nostack)),
            _ => return None,
        }
    }
    if par & 1 != 0 {
        return None;
    }
    Some((par & 0x000F_FFFF_FFFF_F000) | (va & 0xFFF))
}

/// `dc cvac` over `[start, start + len)`, then `dsb sy`, so framebuffer writes reach scan-out.
pub fn clean_dcache(start: usize, len: usize) {
    let line = 4usize << ((ctr_el0() >> 16) & 0xF);
    let mut at = start & !(line - 1);
    while at < start + len {
        // SAFETY: cleaning a line has no architectural effect on its contents.
        unsafe { asm!("dc cvac, {}", in(reg) at, options(nostack, preserves_flags)) };
        at += line;
    }
    // SAFETY: a barrier.
    unsafe { asm!("dsb sy", options(nostack, preserves_flags)) };
}

/// # Safety
/// `addr` must be a 4-byte aligned device or memory address that `translate` accepted.
pub unsafe fn read32(addr: usize) -> u32 {
    core::ptr::read_volatile(addr as *const u32)
}

/// # Safety
/// As [`read32`], for a write.
pub unsafe fn write32(addr: usize, v: u32) {
    core::ptr::write_volatile(addr as *mut u32, v)
}

/// # Safety
/// As [`write32`], 2-byte aligned.
pub unsafe fn write16(addr: usize, v: u16) {
    core::ptr::write_volatile(addr as *mut u16, v)
}

/// # Safety
/// As [`write32`], 8-byte aligned.
pub unsafe fn write64(addr: usize, v: u64) {
    core::ptr::write_volatile(addr as *mut u64, v)
}

pub fn dsb() {
    // SAFETY: a barrier.
    unsafe { asm!("dsb sy", "isb", options(nostack, preserves_flags)) };
}

pub fn halt() -> ! {
    loop {
        // SAFETY: waits for an event.
        unsafe { asm!("wfe", options(nomem, nostack, preserves_flags)) };
    }
}
